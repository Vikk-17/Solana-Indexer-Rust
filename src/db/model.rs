//! Diesel models for the tables declared in `schema.rs`.
//!
//! The `New*` structs are used for inserts. Database-generated IDs and
//! `updated_at` values are intentionally omitted from those structs.

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use serde_json::Value;

#[derive(Debug, Clone, Queryable, Selectable, Identifiable)]
#[diesel(table_name = crate::schema::indexed_slots)]
#[diesel(primary_key(slot))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct IndexedSlot {
    pub slot: i64,
    pub parent_slot: Option<i64>,
    pub blockhash: Option<String>,
    pub block_time: Option<i64>,
    pub block_height: Option<i64>,
    pub txn_count: Option<i32>,
    pub status: String,
    pub error: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Insertable, AsChangeset)]
#[diesel(table_name = crate::schema::indexed_slots)]
#[diesel(treat_none_as_null = true)]
pub struct NewIndexedSlot<'a> {
    pub slot: i64,
    pub parent_slot: Option<i64>,
    pub blockhash: Option<&'a str>,
    pub block_time: Option<i64>,
    pub block_height: Option<i64>,
    pub txn_count: Option<i32>,
    pub status: &'a str,
    pub error: Option<&'a str>,
}

#[derive(Debug, Clone, Queryable, Selectable, Identifiable, Associations)]
#[diesel(table_name = crate::schema::transactions)]
#[diesel(belongs_to(IndexedSlot, foreign_key = slot))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Transaction {
    pub id: i64,
    pub slot: i64,
    pub txn_index: i32,
    pub primary_signature: String,
    pub other_signature: Vec<Option<String>>,
    /// `legacy` for legacy messages, otherwise the version number as text.
    pub version: String,
    pub recent_blockhash: Option<String>,
    /// `None` means execution metadata did not provide a result.
    pub succeeded: Option<bool>,
    pub fee_lamports: Option<i64>,
    pub compute_units: Option<i64>,
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = crate::schema::transactions)]
pub struct NewTransaction<'a> {
    pub slot: i64,
    pub txn_index: i32,
    pub primary_signature: &'a str,
    pub other_signature: Vec<Option<&'a str>>,
    pub version: &'a str,
    pub recent_blockhash: Option<&'a str>,
    pub succeeded: Option<bool>,
    pub fee_lamports: Option<i64>,
    pub compute_units: Option<i64>,
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Queryable, Selectable, Identifiable, Associations)]
#[diesel(table_name = crate::schema::transaction_accounts)]
#[diesel(primary_key(transaction_id, account_index))]
#[diesel(belongs_to(Transaction))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct TransactionAccount {
    pub transaction_id: i64,
    pub account_index: i32,
    pub pubkey: String,
    pub key_source: String,
    pub is_signer: bool,
    pub is_writable: bool,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = crate::schema::transaction_accounts)]
pub struct NewTransactionAccount<'a> {
    pub transaction_id: i64,
    pub account_index: i32,
    pub pubkey: &'a str,
    pub key_source: &'a str,
    pub is_signer: bool,
    pub is_writable: bool,
}

#[derive(Debug, Clone, Queryable, Selectable, Identifiable, Associations)]
#[diesel(table_name = crate::schema::instructions)]
#[diesel(belongs_to(Transaction))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Instruction {
    pub id: i64,
    pub transaction_id: i64,
    pub outer_index: i32,
    /// `None` identifies a top-level instruction; `Some` identifies an inner one.
    pub inner_index: Option<i32>,
    pub stack_height: Option<i32>,
    pub program_id_index: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = crate::schema::instructions)]
pub struct NewInstruction {
    pub transaction_id: i64,
    pub outer_index: i32,
    pub inner_index: Option<i32>,
    pub stack_height: Option<i32>,
    pub program_id_index: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Queryable, Selectable, Identifiable, Associations)]
#[diesel(table_name = crate::schema::instruction_accounts)]
#[diesel(primary_key(instruction_id, account_position))]
#[diesel(belongs_to(Instruction))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct InstructionAccount {
    pub instruction_id: i64,
    pub transaction_id: i64,
    pub account_position: i32,
    pub account_index: i32,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = crate::schema::instruction_accounts)]
pub struct NewInstructionAccount {
    pub instruction_id: i64,
    pub transaction_id: i64,
    pub account_position: i32,
    pub account_index: i32,
}

#[derive(Debug, Clone, Queryable, Selectable, Identifiable)]
#[diesel(table_name = crate::schema::indexer_checkpoints)]
#[diesel(primary_key(pipeline_name))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct IndexerCheckpoint {
    pub pipeline_name: String,
    pub last_completed_slot: Option<i64>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = crate::schema::indexer_checkpoints)]
pub struct NewIndexerCheckpoint<'a> {
    pub pipeline_name: &'a str,
    pub last_completed_slot: Option<i64>,
}
