//! Historical catch-up and gap repair using finalized Solana JSON-RPC.

use anyhow::{Context, Result, ensure};
use futures::{StreamExt, stream};
use tokio_util::sync::CancellationToken;

use crate::{db::repository::Database, ingest::http::SolanaHttpRpc};

const PIPELINE_NAME: &str = "solana-finalized-blocks";
const RANGE_SIZE: u64 = 10_000;
const RPC_CONCURRENCY: usize = 8;

/// Index all finalized slots through `target_slot`, recording only gaps
/// positively identified by getBlocks as skipped slots.
pub async fn backfill_through(
    database: &Database,
    rpc: &SolanaHttpRpc,
    start_slot: i64,
    target_slot: u64,
    cancellation: &CancellationToken,
) -> Result<()> {
    ensure!(start_slot >= 0, "start_slot cannot be negative");
    let Some(checkpoint) = database.checkpoint(PIPELINE_NAME).await? else {
        anyhow::bail!("checkpoint must be initialized before backfill");
    };
    let next_slot = checkpoint
        .last_completed_slot
        .map(|slot| slot.checked_add(1).context("checkpoint slot overflow"))
        .transpose()?
        .unwrap_or(start_slot);
    let target = i64::try_from(target_slot).context("target slot exceeds PostgreSQL BIGINT")?;
    if next_slot > target {
        return Ok(());
    }

    let first_available = rpc.first_available_block().await?;
    ensure!(
        u64::try_from(next_slot).context("negative checkpoint next slot")? >= first_available,
        "HTTP RPC history starts at slot {first_available}, after required slot {next_slot}; use an archival RPC endpoint"
    );

    let mut range_start = u64::try_from(next_slot).context("negative checkpoint next slot")?;
    while range_start <= target_slot {
        if cancellation.is_cancelled() {
            return Ok(());
        }
        let range_end = range_start.saturating_add(RANGE_SIZE - 1).min(target_slot);
        let produced = tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            result = rpc.blocks(range_start, range_end) => result
                .with_context(|| format!("listing produced slots {range_start}..={range_end}"))?,
        };

        let mut cursor = range_start;
        let mut fetched = stream::iter(produced.into_iter().map(|slot| {
            let rpc = rpc.clone();
            async move { (slot, rpc.block(slot).await) }
        }))
        .buffered(RPC_CONCURRENCY);

        loop {
            let next = tokio::select! {
                _ = cancellation.cancelled() => return Ok(()),
                next = fetched.next() => next,
            };
            let Some((slot, block_result)) = next else {
                break;
            };
            if cursor < slot {
                database
                    .mark_slots_skipped_range(
                        PIPELINE_NAME,
                        i64::try_from(cursor).context("skipped slot exceeds BIGINT")?,
                        i64::try_from(slot - 1).context("skipped slot exceeds BIGINT")?,
                    )
                    .await?;
            }
            let block = block_result.with_context(|| format!("fetching finalized block {slot}"))?;
            database.persist_slot(PIPELINE_NAME, &block).await?;
            tracing::info!(
                slot,
                transactions = block.transactions.len(),
                "backfilled finalized slot"
            );
            cursor = slot.checked_add(1).context("slot overflow")?;
        }

        if cursor <= range_end {
            database
                .mark_slots_skipped_range(
                    PIPELINE_NAME,
                    i64::try_from(cursor).context("skipped slot exceeds BIGINT")?,
                    i64::try_from(range_end).context("skipped slot exceeds BIGINT")?,
                )
                .await?;
        }
        range_start = range_end.saturating_add(1);
    }
    Ok(())
}
