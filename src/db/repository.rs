//! PostgreSQL connection pool and atomic slot persistence.
//!
//! This module accepts normalized, source-independent records. Yellowstone and
//! HTTP ingestion should both convert their payloads to these records before
//! calling `persist_slot`.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, ensure};
use diesel::{
    QueryDsl, SelectableHelper,
    prelude::*,
    sql_types::{BigInt, Nullable, Text},
};
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl,
    pooled_connection::{AsyncDieselConnectionManager, ManagerConfig, deadpool::Pool},
};
use futures::FutureExt;
use serde_json::Value;
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::{
    db::model::{
        NewIndexedSlot, NewIndexerCheckpoint, NewInstruction, NewInstructionAccount,
        NewTransaction, NewTransactionAccount,
    },
    schema::{
        indexed_slots, indexer_checkpoints, instruction_accounts, instructions,
        transaction_accounts, transactions,
    },
};

type PgPool = Pool<AsyncPgConnection>;

pub const LIVE_PIPELINE_NAME: &str = "solana-live-blocks";

/// Database handle. Cloning it cheaply clones the underlying connection pool.
#[derive(Clone)]
pub struct Database {
    pool: PgPool,
}

impl Database {
    pub async fn connect(database_url: &str) -> Result<Self> {
        ensure!(
            !database_url.trim().is_empty(),
            "DATABASE_URL cannot be empty"
        );
        let tls = MakeRustlsConnect::with_webpki_roots();
        let mut manager_config = ManagerConfig::<AsyncPgConnection>::default();
        manager_config.custom_setup = Box::new(move |database_url| {
            let tls = tls.clone();
            async move {
                let (client, connection) = tokio_postgres::connect(database_url, tls)
                    .await
                    .map_err(|error| diesel::ConnectionError::BadConnection(error.to_string()))?;
                AsyncPgConnection::try_from_client_and_connection(client, connection).await
            }
            .boxed()
        });
        let manager = AsyncDieselConnectionManager::<AsyncPgConnection>::new_with_config(
            database_url,
            manager_config,
        );
        let pool = Pool::builder(manager)
            .max_size(10)
            .build()
            .context("creating PostgreSQL connection pool")?;
        drop(
            pool.get()
                .await
                .context("connecting to PostgreSQL with DATABASE_URL")?,
        );
        Ok(Self { pool })
    }

    /// Initialize a pipeline checkpoint once. `first_slot` defines where this
    /// pipeline's contiguous coverage begins; later calls do not reset progress.
    pub async fn initialize_checkpoint(&self, pipeline_name: &str, first_slot: i64) -> Result<()> {
        ensure!(first_slot >= 0, "first_slot cannot be negative");
        ensure!(
            !pipeline_name.trim().is_empty(),
            "pipeline_name cannot be empty"
        );

        let mut connection = self
            .pool
            .get()
            .await
            .context("getting PostgreSQL connection")?;
        let checkpoint = NewIndexerCheckpoint {
            pipeline_name,
            last_completed_slot: first_slot.checked_sub(1),
        };

        diesel::insert_into(indexer_checkpoints::table)
            .values(&checkpoint)
            .on_conflict(indexer_checkpoints::pipeline_name)
            .do_nothing()
            .execute(&mut connection)
            .await
            .context("initializing indexer checkpoint")?;

        Ok(())
    }

    /// Return the last contiguous completed slot for a pipeline. `None` means
    /// the checkpoint exists but no slot has completed since its start slot.
    pub async fn checkpoint(
        &self,
        pipeline_name: &str,
    ) -> Result<Option<crate::db::model::IndexerCheckpoint>> {
        ensure!(
            !pipeline_name.trim().is_empty(),
            "pipeline_name cannot be empty"
        );
        let mut connection = self
            .pool
            .get()
            .await
            .context("getting PostgreSQL connection")?;
        let checkpoint = indexer_checkpoints::table
            .find(pipeline_name)
            .select(crate::db::model::IndexerCheckpoint::as_select())
            .first::<crate::db::model::IndexerCheckpoint>(&mut connection)
            .await
            .optional()
            .context("loading indexer checkpoint")?;
        Ok(checkpoint)
    }

    /// Atomically replaces one slot's transaction data and marks the slot
    /// complete. Replaying a slot is safe: old child rows are deleted and
    /// rebuilt in the same SQL transaction, so errors restore the old data.
    pub async fn persist_slot(&self, pipeline_name: &str, slot: &NormalizedSlot) -> Result<()> {
        self.persist_slot_inner(pipeline_name, slot, false).await
    }

    /// Persist a Yellowstone block and update a separate monotonic live
    /// watermark in the same transaction. Historical contiguous progress is
    /// still tracked by `pipeline_name`.
    pub async fn persist_live_slot(
        &self,
        pipeline_name: &str,
        slot: &NormalizedSlot,
    ) -> Result<()> {
        self.persist_slot_inner(pipeline_name, slot, true).await
    }

    async fn persist_slot_inner(
        &self,
        pipeline_name: &str,
        slot: &NormalizedSlot,
        is_live: bool,
    ) -> Result<()> {
        ensure!(
            !pipeline_name.trim().is_empty(),
            "pipeline_name cannot be empty"
        );
        validate_slot(slot)?;
        let mut connection = self
            .pool
            .get()
            .await
            .context("getting PostgreSQL connection")?;

        connection
            .transaction::<_, anyhow::Error, _>(async move |connection| {
                persist_slot_transaction(connection, slot).await?;
                advance_checkpoint(connection, pipeline_name).await?;
                if is_live {
                    advance_live_watermark(connection, slot.slot).await?;
                }
                Ok(())
            })
            .await?;

        Ok(())
    }

    /// Mark a proven range of slots with no block. The range insert is one SQL
    /// statement; existing complete block rows are protected from overwrite.
    pub async fn mark_slots_skipped_range(
        &self,
        pipeline_name: &str,
        first_slot: i64,
        last_slot: i64,
    ) -> Result<()> {
        ensure!(first_slot >= 0, "first_slot cannot be negative");
        ensure!(last_slot >= first_slot, "last_slot is before first_slot");
        ensure!(
            !pipeline_name.trim().is_empty(),
            "pipeline_name cannot be empty"
        );
        let mut connection = self
            .pool
            .get()
            .await
            .context("getting PostgreSQL connection")?;

        connection
            .transaction::<_, anyhow::Error, _>(async move |connection| {
                let complete_count: i64 = indexed_slots::table
                    .filter(indexed_slots::slot.between(first_slot, last_slot))
                    .filter(indexed_slots::status.eq("complete"))
                    .count()
                    .get_result(connection)
                    .await
                    .context("checking for complete blocks in skipped range")?;
                ensure!(
                    complete_count == 0,
                    "cannot mark range {first_slot}..={last_slot} skipped because it contains a complete block"
                );

                diesel::sql_query(
                    "INSERT INTO indexed_slots \
                     (slot, parent_slot, blockhash, block_time, block_height, txn_count, status, error) \
                     SELECT slot, NULL, NULL, NULL, NULL, NULL, 'skipped', NULL \
                     FROM generate_series($1::BIGINT, $2::BIGINT) AS generated(slot) \
                     ON CONFLICT (slot) DO UPDATE SET \
                       parent_slot = NULL, blockhash = NULL, block_time = NULL, \
                       block_height = NULL, txn_count = NULL, status = 'skipped', \
                       error = NULL, updated_at = now() \
                     WHERE indexed_slots.status IN ('pending', 'failed', 'skipped')",
                )
                .bind::<BigInt, _>(first_slot)
                .bind::<BigInt, _>(last_slot)
                .execute(connection)
                .await
                .context("recording skipped slot range")?;

                advance_checkpoint(connection, pipeline_name).await
            })
            .await
    }
}

async fn advance_live_watermark(connection: &mut AsyncPgConnection, slot: i64) -> Result<()> {
    diesel::sql_query(
        "INSERT INTO indexer_checkpoints (pipeline_name, last_completed_slot) \
         VALUES ($1, $2) \
         ON CONFLICT (pipeline_name) DO UPDATE SET \
           last_completed_slot = GREATEST( \
             COALESCE(indexer_checkpoints.last_completed_slot, -1), \
             EXCLUDED.last_completed_slot \
           ), \
           updated_at = now()",
    )
    .bind::<Text, _>(LIVE_PIPELINE_NAME)
    .bind::<BigInt, _>(slot)
    .execute(connection)
    .await
    .context("advancing live block watermark")?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct NormalizedSlot {
    pub slot: i64,
    pub parent_slot: Option<i64>,
    pub blockhash: Option<String>,
    /// Unix timestamp in seconds.
    pub block_time: Option<i64>,
    pub block_height: Option<i64>,
    pub transactions: Vec<NormalizedTransaction>,
}

#[derive(Debug, Clone)]
pub struct NormalizedTransaction {
    pub txn_index: i32,
    pub primary_signature: String,
    pub other_signatures: Vec<String>,
    /// `legacy` for a legacy message; otherwise the version number as text.
    pub version: String,
    pub recent_blockhash: Option<String>,
    pub succeeded: Option<bool>,
    pub fee_lamports: Option<i64>,
    pub compute_units: Option<i64>,
    /// Source-neutral JSON containing optional execution metadata.
    pub metadata: Option<Value>,
    /// Account list order must match the indexes used by compiled instructions.
    pub accounts: Vec<NormalizedAccount>,
    pub instructions: Vec<NormalizedInstruction>,
}

#[derive(Debug, Clone)]
pub struct NormalizedAccount {
    pub account_index: i32,
    pub pubkey: String,
    pub key_source: AccountKeySource,
    pub is_signer: bool,
    pub is_writable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountKeySource {
    Static,
    LookupWritable,
    LookupReadonly,
}

impl AccountKeySource {
    fn as_db_value(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::LookupWritable => "lookup_writable",
            Self::LookupReadonly => "lookup_readonly",
        }
    }
}

#[derive(Debug, Clone)]
pub struct NormalizedInstruction {
    /// Index of the top-level instruction that owns this instruction.
    pub outer_index: i32,
    /// `None` for a top-level instruction; inner execution order otherwise.
    pub inner_index: Option<i32>,
    pub stack_height: Option<i32>,
    pub program_id_index: i32,
    /// Raw instruction data bytes.
    pub data: Vec<u8>,
    /// Ordered indexes into `NormalizedTransaction::accounts`.
    pub account_indices: Vec<i32>,
}

async fn persist_slot_transaction(
    connection: &mut AsyncPgConnection,
    slot: &NormalizedSlot,
) -> Result<()> {
    let transaction_count = i32::try_from(slot.transactions.len())
        .context("slot transaction count exceeds PostgreSQL INTEGER range")?;
    let slot_row = NewIndexedSlot {
        slot: slot.slot,
        parent_slot: slot.parent_slot,
        blockhash: slot.blockhash.as_deref(),
        block_time: slot.block_time,
        block_height: slot.block_height,
        txn_count: Some(transaction_count),
        status: "complete",
        error: None,
    };

    diesel::insert_into(indexed_slots::table)
        .values(&slot_row)
        .on_conflict(indexed_slots::slot)
        .do_update()
        .set((&slot_row, indexed_slots::updated_at.eq(diesel::dsl::now)))
        .execute(connection)
        .await
        .context("upserting indexed slot")?;

    // Cascades remove account, instruction, and instruction-account rows.
    diesel::delete(transactions::table.filter(transactions::slot.eq(slot.slot)))
        .execute(connection)
        .await
        .context("replacing existing slot transactions")?;

    if slot.transactions.is_empty() {
        return Ok(());
    }

    let transaction_rows: Vec<NewTransaction<'_>> = slot
        .transactions
        .iter()
        .map(|transaction| NewTransaction {
            slot: slot.slot,
            txn_index: transaction.txn_index,
            primary_signature: &transaction.primary_signature,
            other_signature: transaction
                .other_signatures
                .iter()
                .map(|signature| Some(signature.as_str()))
                .collect(),
            version: &transaction.version,
            recent_blockhash: transaction.recent_blockhash.as_deref(),
            succeeded: transaction.succeeded,
            fee_lamports: transaction.fee_lamports,
            compute_units: transaction.compute_units,
            metadata: transaction.metadata.clone(),
        })
        .collect();

    let mut inserted_transactions = Vec::with_capacity(transaction_rows.len());
    for chunk in transaction_rows.chunks(500) {
        inserted_transactions.extend(
            diesel::insert_into(transactions::table)
                .values(chunk)
                .returning((transactions::txn_index, transactions::id))
                .load::<(i32, i64)>(connection)
                .await
                .context("inserting slot transactions")?,
        );
    }
    let transaction_ids: HashMap<i32, i64> = inserted_transactions.into_iter().collect();

    let mut account_rows = Vec::new();
    let mut instruction_rows = Vec::new();
    let mut instruction_account_indexes = Vec::new();

    for transaction in &slot.transactions {
        let transaction_id = *transaction_ids
            .get(&transaction.txn_index)
            .context("inserted transaction ID was not returned")?;

        account_rows.extend(
            transaction
                .accounts
                .iter()
                .map(|account| NewTransactionAccount {
                    transaction_id,
                    account_index: account.account_index,
                    pubkey: &account.pubkey,
                    key_source: account.key_source.as_db_value(),
                    is_signer: account.is_signer,
                    is_writable: account.is_writable,
                }),
        );

        for instruction in &transaction.instructions {
            instruction_rows.push(NewInstruction {
                transaction_id,
                outer_index: instruction.outer_index,
                inner_index: instruction.inner_index,
                stack_height: instruction.stack_height,
                program_id_index: instruction.program_id_index,
                data: instruction.data.clone(),
            });
            instruction_account_indexes.push((
                transaction_id,
                instruction.outer_index,
                instruction.inner_index,
                instruction.account_indices.as_slice(),
            ));
        }
    }

    if !account_rows.is_empty() {
        for chunk in account_rows.chunks(2_000) {
            diesel::insert_into(transaction_accounts::table)
                .values(chunk)
                .execute(connection)
                .await
                .context("inserting transaction accounts")?;
        }
    }

    if !instruction_rows.is_empty() {
        let mut inserted_instructions = Vec::with_capacity(instruction_rows.len());
        for chunk in instruction_rows.chunks(1_000) {
            inserted_instructions.extend(
                diesel::insert_into(instructions::table)
                    .values(chunk)
                    .returning((
                        instructions::id,
                        instructions::transaction_id,
                        instructions::outer_index,
                        instructions::inner_index,
                    ))
                    .load::<(i64, i64, i32, Option<i32>)>(connection)
                    .await
                    .context("inserting instructions")?,
            );
        }

        let instruction_ids: HashMap<(i64, i32, Option<i32>), i64> = inserted_instructions
            .into_iter()
            .map(|(id, transaction_id, outer_index, inner_index)| {
                ((transaction_id, outer_index, inner_index), id)
            })
            .collect();

        let mut instruction_account_rows = Vec::new();
        for (transaction_id, outer_index, inner_index, account_indexes) in
            instruction_account_indexes
        {
            let instruction_id = *instruction_ids
                .get(&(transaction_id, outer_index, inner_index))
                .context("inserted instruction ID was not returned")?;

            for (position, account_index) in account_indexes.iter().enumerate() {
                instruction_account_rows.push(NewInstructionAccount {
                    instruction_id,
                    transaction_id,
                    account_position: i32::try_from(position)
                        .context("instruction account position exceeds INTEGER range")?,
                    account_index: *account_index,
                });
            }
        }

        if !instruction_account_rows.is_empty() {
            for chunk in instruction_account_rows.chunks(3_000) {
                diesel::insert_into(instruction_accounts::table)
                    .values(chunk)
                    .execute(connection)
                    .await
                    .context("inserting instruction account references")?;
            }
        }
    }

    Ok(())
}

async fn advance_checkpoint(connection: &mut AsyncPgConnection, pipeline_name: &str) -> Result<()> {
    use indexer_checkpoints::dsl as checkpoint;

    let mut current = checkpoint::indexer_checkpoints
        .filter(checkpoint::pipeline_name.eq(pipeline_name))
        .for_update()
        .select(crate::db::model::IndexerCheckpoint::as_select())
        .first::<crate::db::model::IndexerCheckpoint>(connection)
        .await
        .context("loading checkpoint; initialize it before indexing")?;
    let original = current.last_completed_slot;
    let start_slot = match original {
        Some(last) => match last.checked_add(1) {
            Some(next) => next,
            None => return Ok(()),
        },
        None => 0,
    };
    let maximum_slot = indexed_slots::table
        .filter(indexed_slots::status.eq_any(["complete", "skipped"]))
        .select(diesel::dsl::max(indexed_slots::slot))
        .first::<Option<i64>>(connection)
        .await
        .context("finding highest indexed slot")?;

    if let Some(maximum_slot) = maximum_slot.filter(|maximum| *maximum >= start_slot) {
        let first_gap = diesel::sql_query(
            "SELECT MIN(candidate.expected_slot) AS slot \
             FROM ( \
               SELECT slot, ($1::BIGINT + ROW_NUMBER() OVER (ORDER BY slot) - 1)::BIGINT AS expected_slot \
               FROM indexed_slots \
               WHERE slot BETWEEN $1::BIGINT AND $2::BIGINT \
                 AND status IN ('complete', 'skipped') \
             ) AS candidate \
             WHERE candidate.slot <> candidate.expected_slot",
        )
        .bind::<BigInt, _>(start_slot)
        .bind::<BigInt, _>(maximum_slot)
        .get_result::<NullableI64>(connection)
        .await
        .context("finding first incomplete slot")?
        .slot;

        current.last_completed_slot =
            first_gap.map_or(Some(maximum_slot), |gap| gap.checked_sub(1));
    }

    if current.last_completed_slot != original {
        diesel::update(checkpoint::indexer_checkpoints.find(pipeline_name))
            .set((
                checkpoint::last_completed_slot.eq(current.last_completed_slot),
                checkpoint::updated_at.eq(diesel::dsl::now),
            ))
            .execute(connection)
            .await
            .context("advancing contiguous slot checkpoint")?;
    }

    Ok(())
}

#[derive(QueryableByName)]
struct NullableI64 {
    #[diesel(sql_type = Nullable<BigInt>)]
    slot: Option<i64>,
}

fn validate_slot(slot: &NormalizedSlot) -> Result<()> {
    ensure!(slot.slot >= 0, "slot cannot be negative");
    i32::try_from(slot.transactions.len())
        .context("slot transaction count exceeds PostgreSQL INTEGER range")?;

    let mut transaction_indexes = HashSet::new();
    let mut signatures = HashSet::new();

    for transaction in &slot.transactions {
        ensure!(
            transaction.txn_index >= 0,
            "transaction index cannot be negative"
        );
        ensure!(
            transaction_indexes.insert(transaction.txn_index),
            "duplicate transaction index {} in slot {}",
            transaction.txn_index,
            slot.slot
        );
        ensure!(
            !transaction.primary_signature.is_empty(),
            "transaction primary signature cannot be empty"
        );
        ensure!(
            signatures.insert(&transaction.primary_signature),
            "duplicate transaction signature in slot {}",
            slot.slot
        );
        ensure!(
            !transaction.version.is_empty(),
            "transaction version cannot be empty"
        );

        let mut account_indexes = HashSet::new();
        for account in &transaction.accounts {
            ensure!(
                account.account_index >= 0,
                "account index cannot be negative"
            );
            ensure!(
                !account.pubkey.is_empty(),
                "transaction account pubkey cannot be empty"
            );
            ensure!(
                account_indexes.insert(account.account_index),
                "duplicate transaction account index {}",
                account.account_index
            );
        }
        for expected_index in 0..transaction.accounts.len() {
            let expected_index = i32::try_from(expected_index)
                .context("transaction account count exceeds INTEGER range")?;
            ensure!(
                account_indexes.contains(&expected_index),
                "transaction account indexes must be contiguous from zero; missing {expected_index}"
            );
        }

        let mut instruction_orders = HashSet::new();
        for instruction in &transaction.instructions {
            ensure!(
                instruction.outer_index >= 0,
                "outer instruction index cannot be negative"
            );
            ensure!(
                instruction.program_id_index >= 0,
                "program ID index cannot be negative"
            );
            if let Some(inner_index) = instruction.inner_index {
                ensure!(
                    inner_index >= 0,
                    "inner instruction index cannot be negative"
                );
            }
            ensure!(
                instruction_orders.insert((instruction.outer_index, instruction.inner_index)),
                "duplicate instruction order ({}, {:?})",
                instruction.outer_index,
                instruction.inner_index
            );
            ensure!(
                account_indexes.contains(&instruction.program_id_index),
                "instruction program ID index {} is outside its account list",
                instruction.program_id_index
            );
            for account_index in &instruction.account_indices {
                ensure!(
                    account_indexes.contains(account_index),
                    "instruction account index {account_index} is outside its transaction account list"
                );
            }
        }

        for signature in &transaction.other_signatures {
            ensure!(
                !signature.is_empty(),
                "additional transaction signature cannot be empty"
            );
            ensure!(
                signatures.insert(signature),
                "duplicate transaction signature in slot {}",
                slot.slot
            );
        }
    }

    if let Some(blockhash) = &slot.blockhash {
        ensure!(
            !blockhash.is_empty(),
            "blockhash cannot be empty when provided"
        );
    }

    if let Some(parent_slot) = slot.parent_slot {
        ensure!(parent_slot >= 0, "parent_slot cannot be negative");
    }

    Ok(())
}
