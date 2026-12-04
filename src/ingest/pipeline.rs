//! Runs historical catch-up and finalized live ingestion concurrently.

use std::time::Duration;

use anyhow::{Context, Result};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::{
    config::AppConfig,
    db::repository::{Database, LIVE_PIPELINE_NAME},
    ingest::{backfill::backfill_through, grpc, http::SolanaHttpRpc},
};

const HISTORY_PIPELINE_NAME: &str = "solana-finalized-blocks";

pub async fn run(
    config: AppConfig,
    database: Database,
    cancellation: CancellationToken,
) -> Result<()> {
    database
        .initialize_checkpoint(HISTORY_PIPELINE_NAME, config.start_slot)
        .await?;
    let rpc = SolanaHttpRpc::new(config.http_rpc_url.clone(), config.http_requests_per_second)?;

    // These workers share the database and RPC client, but have different jobs:
    // HTTP fills contiguous history; Yellowstone stores current finalized slots.
    tokio::try_join!(
        run_history_worker(
            config.start_slot,
            database.clone(),
            rpc.clone(),
            cancellation.clone(),
        ),
        run_live_worker(config, database, cancellation),
    )?;
    Ok(())
}

async fn run_history_worker(
    start_slot: i64,
    database: Database,
    rpc: SolanaHttpRpc,
    cancellation: CancellationToken,
) -> Result<()> {
    let mut retry_delay = Duration::from_secs(1);
    loop {
        if cancellation.is_cancelled() {
            return Ok(());
        }
        let result = tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            result = async {
                let finalized = rpc
                    .finalized_slot()
                    .await
                    .context("reading finalized HTTP head for historical worker")?;
                backfill_through(&database, &rpc, start_slot, finalized, &cancellation).await
            } => result,
        };

        if let Err(error) = result {
            tracing::error!(error = ?error, "historical backfill worker failed; retrying");
            wait_or_cancel(retry_delay, &cancellation).await;
            retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
        } else {
            retry_delay = Duration::from_secs(1);
            wait_or_cancel(Duration::from_millis(500), &cancellation).await;
        }
    }
}

async fn run_live_worker(
    config: AppConfig,
    database: Database,
    cancellation: CancellationToken,
) -> Result<()> {
    let mut retry_delay = Duration::from_secs(1);
    loop {
        if cancellation.is_cancelled() {
            return Ok(());
        }

        let previous_live_slot = database
            .checkpoint(LIVE_PIPELINE_NAME)
            .await?
            .and_then(|checkpoint| checkpoint.last_completed_slot);
        tracing::info!(
            previous_live_slot = ?previous_live_slot,
            "starting live-only Yellowstone subscription"
        );
        let result = tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            result = grpc::run_once(&config, &database, &cancellation) => result,
        };
        match result {
            Ok(()) if cancellation.is_cancelled() => return Ok(()),
            Ok(()) => tracing::warn!("Yellowstone subscription returned; reconnecting"),
            Err(error) => {
                tracing::error!(error = ?error, "Yellowstone subscription failed; reconnecting")
            }
        }
        wait_or_cancel(retry_delay, &cancellation).await;
        retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
    }
}

async fn wait_or_cancel(duration: Duration, cancellation: &CancellationToken) {
    tokio::select! {
        _ = cancellation.cancelled() => {},
        _ = sleep(duration) => {},
    }
}
