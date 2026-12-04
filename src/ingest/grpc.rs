use std::collections::HashMap;

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use yellowstone_grpc_client::{ClientTlsConfig, GeyserGrpcClient};
use yellowstone_grpc_proto::geyser::{
    CommitmentLevel, SubscribeRequest, SubscribeRequestFilterTransactions,
    subscribe_update::UpdateOneof,
};

use crate::config::AppConfig;

pub struct Ingestor;

impl Ingestor {
    /// Connect to Yellowstone, install the filter, and consume updates for the
    /// lifetime of the process. A stream ending is treated as an error so the
    /// process supervisor can restart us until reconnect/backoff is added.
    pub async fn run(config: &AppConfig) -> Result<()> {
        tracing::info!(endpoint = %config.grpc_endpoint, "connecting to Yellowstone gRPC");

        let tls_config = ClientTlsConfig::new().with_native_roots();
        let mut client = GeyserGrpcClient::build_from_shared(config.grpc_endpoint.clone())?
            .x_token((!config.grpc_token.is_empty()).then(|| config.grpc_token.clone()))?
            .tls_config(tls_config)?
            .connect()
            .await
            .context("connecting to Yellowstone gRPC endpoint")?;

        let mut transactions = HashMap::new();
        transactions.insert(
            "target_program".to_owned(),
            SubscribeRequestFilterTransactions {
                account_include: vec![config.target_program_id.clone()],
                failed: None,
                vote: Some(false),
                ..Default::default()
            },
        );
        let request = SubscribeRequest {
            transactions,
            commitment: Some(CommitmentLevel::Confirmed as i32),
            ..Default::default()
        };

        let (mut sink, mut stream) = client.subscribe().await?;
        sink.send(request)
            .await
            .context("sending Yellowstone subscription")?;
        tracing::info!(program_id = %config.target_program_id, "subscribed to confirmed transactions");

        // awaits for the next item from the stream
        while let Some(update) = stream.next().await {
            let update = update.context("reading Yellowstone update")?;
            match update.update_oneof {
                Some(UpdateOneof::Transaction(transaction_update)) => {
                    let slot = transaction_update.slot;
                    if let Some(transaction) = transaction_update.transaction {
                        // Yellowstone sends the signature as raw 64-byte data.
                        // Keep it explicit as hex until the persistence layer
                        // introduces canonical Solana signature parsing.
                        let signature = hex(&transaction.signature);
                        tracing::info!(
                            slot,
                            index = transaction.index,
                            signature = %signature,
                            "received transaction update"
                        );
                    } else {
                        tracing::warn!(slot, "transaction update has no transaction payload");
                    }
                }
                Some(other) => tracing::debug!(update = ?other, "ignoring non-transaction update"),
                None => tracing::debug!("ignoring empty Yellowstone update"),
            }
        }

        anyhow::bail!("Yellowstone subscription stream ended")
    }
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hex_raw_bytes() {
        let raw_bytes: &[u8] = &[
            181, 1, 74, 255, 0, 156, 46, 125, 163, 31, 200, 96, 228, 55, 138, 91,
        ];
        let hex_result = hex(raw_bytes);
        assert_eq!(hex_result, "b5014aff009c2e7da31fc860e4378a5b");
    }
}
