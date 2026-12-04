//! Finalized full-block subscription from Yellowstone Geyser.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use futures::{SinkExt, StreamExt};
use tokio_util::sync::CancellationToken;
use yellowstone_grpc_client::{ClientTlsConfig, GeyserGrpcClient};
use yellowstone_grpc_proto::geyser::{
    CommitmentLevel, SubscribeRequest, SubscribeRequestFilterBlocks, SubscribeRequestPing,
    subscribe_update::UpdateOneof,
};

use crate::{config::AppConfig, db::repository::Database, ingest::normalize::normalize_block};

const PIPELINE_NAME: &str = "solana-finalized-blocks";

/// Run one Yellowstone connection. Returning an error asks the outer pipeline
/// to repair from HTTP and reconnect from the durable checkpoint.
pub async fn run_once(
    config: &AppConfig,
    database: &Database,
    cancellation: &CancellationToken,
) -> Result<()> {
    tracing::info!(endpoint = %config.grpc_endpoint, "connecting to Yellowstone gRPC");
    let tls_config = ClientTlsConfig::new().with_native_roots();
    let mut client = GeyserGrpcClient::build_from_shared(config.grpc_endpoint.clone())?
        .x_token((!config.grpc_token.is_empty()).then(|| config.grpc_token.clone()))?
        .tls_config(tls_config)?
        .max_decoding_message_size(64 * 1024 * 1024)
        .connect()
        .await
        .context("connecting to Yellowstone gRPC endpoint")?;

    let mut blocks = HashMap::new();
    blocks.insert(
        "complete_blocks".to_owned(),
        SubscribeRequestFilterBlocks {
            include_transactions: Some(true),
            include_accounts: Some(false),
            include_entries: Some(false),
            ..Default::default()
        },
    );
    let request = SubscribeRequest {
        blocks,
        commitment: Some(CommitmentLevel::Finalized as i32),
        // This Yellowstone provider rejects replay requests. Historical slots
        // and reconnect gaps are recovered by the concurrent HTTP worker.
        from_slot: None,
        ..Default::default()
    };
    let (mut sink, mut stream) = client.subscribe().await?;
    sink.send(request)
        .await
        .context("sending finalized block subscription")?;
    tracing::info!("subscribed to live finalized complete blocks");

    let mut ping_id = 0_i32;
    loop {
        let update = tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            update = stream.next() => update,
        };
        let Some(update) = update else {
            anyhow::bail!("Yellowstone finalized block stream ended");
        };
        let update = update.context("reading Yellowstone block update")?;
        match update.update_oneof {
            Some(UpdateOneof::Block(block)) => {
                let slot = i64::try_from(block.slot).context("block slot exceeds BIGINT")?;
                let parent_slot =
                    i64::try_from(block.parent_slot).context("block parent slot exceeds BIGINT")?;
                ensure!(
                    parent_slot < slot || slot == 0,
                    "block {slot} has invalid parent {parent_slot}"
                );
                let normalized = normalize_block(block)
                    .with_context(|| format!("normalizing finalized block {slot}"))?;
                database
                    .persist_live_slot(PIPELINE_NAME, &normalized)
                    .await?;
                tracing::info!(
                    slot,
                    parent_slot,
                    transactions = normalized.transactions.len(),
                    "persisted live finalized slot"
                );
            }
            Some(UpdateOneof::Ping(_)) => {
                ping_id = ping_id.wrapping_add(1);
                sink.send(SubscribeRequest {
                    ping: Some(SubscribeRequestPing { id: ping_id }),
                    ..Default::default()
                })
                .await
                .context("replying to Yellowstone ping")?;
            }
            Some(UpdateOneof::Pong(_)) | None => {}
            Some(other) => {
                tracing::debug!(update = ?other, "ignoring non-block Yellowstone update")
            }
        }
    }
}
