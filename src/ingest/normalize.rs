//! Convert Yellowstone's protobuf block payload into source-neutral records.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use yellowstone_grpc_proto::{
    geyser::{SubscribeUpdateBlock, SubscribeUpdateTransactionInfo},
    solana::storage::confirmed_block::{Message, TransactionStatusMeta},
};

use crate::db::repository::{
    AccountKeySource, NormalizedAccount, NormalizedInstruction, NormalizedSlot,
    NormalizedTransaction,
};

pub fn normalize_block(block: SubscribeUpdateBlock) -> Result<NormalizedSlot> {
    let slot = u64_to_i64(block.slot, "slot")?;
    let parent_slot = u64_to_i64(block.parent_slot, "parent_slot")?;
    let expected_transactions = usize::try_from(block.executed_transaction_count)
        .context("executed transaction count does not fit this platform")?;
    ensure!(
        expected_transactions == block.transactions.len(),
        "block {slot} says it contains {expected_transactions} transactions, but carried {}",
        block.transactions.len()
    );

    let transactions = block
        .transactions
        .iter()
        .map(normalize_transaction)
        .collect::<Result<Vec<_>>>()?;
    let mut transactions = transactions;
    transactions.sort_by_key(|transaction| transaction.txn_index);

    ensure!(
        !block.blockhash.is_empty(),
        "finalized block {slot} has an empty blockhash"
    );

    Ok(NormalizedSlot {
        slot,
        parent_slot: Some(parent_slot),
        blockhash: nonempty(block.blockhash),
        block_time: block.block_time.map(|time| time.timestamp),
        block_height: block
            .block_height
            .map(|height| u64_to_i64(height.block_height, "block_height"))
            .transpose()?,
        transactions,
    })
}

fn normalize_transaction(info: &SubscribeUpdateTransactionInfo) -> Result<NormalizedTransaction> {
    let transaction = info
        .transaction
        .as_ref()
        .context("block transaction is missing its transaction message")?;
    let message = transaction
        .message
        .as_ref()
        .context("transaction is missing its message")?;
    let first_signature = transaction
        .signatures
        .first()
        .context("transaction has no signatures")?;
    ensure!(
        !info.signature.is_empty(),
        "Yellowstone transaction info has an empty signature"
    );
    ensure!(
        first_signature == &info.signature,
        "transaction's first signature does not match the block transaction signature"
    );

    let primary_signature = signature_to_base58(first_signature)?;
    let other_signatures = transaction.signatures[1..]
        .iter()
        .map(|signature| signature_to_base58(signature))
        .collect::<Result<Vec<_>>>()?;

    let meta = info.meta.as_ref();
    let accounts = normalize_accounts(message, meta)?;
    let top_level_instruction_count = message.instructions.len();

    let mut instructions = Vec::new();
    for (outer_index, instruction) in message.instructions.iter().enumerate() {
        instructions.push(NormalizedInstruction {
            outer_index: usize_to_i32(outer_index, "outer instruction index")?,
            inner_index: None,
            stack_height: Some(1),
            program_id_index: u32_to_i32(instruction.program_id_index, "program ID index")?,
            data: instruction.data.clone(),
            account_indices: instruction
                .accounts
                .iter()
                .map(|index| i32::from(*index))
                .collect(),
        });
    }

    if let Some(meta) = meta {
        for group in &meta.inner_instructions {
            let outer_index = u32_to_i32(group.index, "inner instruction parent index")?;
            let outer_index_usize = usize::try_from(group.index)
                .context("inner instruction parent index does not fit this platform")?;
            ensure!(
                outer_index_usize < top_level_instruction_count,
                "inner instruction refers to missing top-level instruction {}",
                group.index
            );
            for (inner_index, instruction) in group.instructions.iter().enumerate() {
                instructions.push(NormalizedInstruction {
                    outer_index,
                    inner_index: Some(usize_to_i32(inner_index, "inner instruction index")?),
                    stack_height: instruction
                        .stack_height
                        .map(|height| u32_to_i32(height, "instruction stack height"))
                        .transpose()?,
                    program_id_index: u32_to_i32(
                        instruction.program_id_index,
                        "inner instruction program ID index",
                    )?,
                    data: instruction.data.clone(),
                    account_indices: instruction
                        .accounts
                        .iter()
                        .map(|index| i32::from(*index))
                        .collect(),
                });
            }
        }
    }

    let version = if message.config.is_some() {
        "1".to_owned()
    } else if message.versioned {
        "0".to_owned()
    } else {
        "legacy".to_owned()
    };

    ensure!(
        message.recent_blockhash.len() == 32,
        "transaction recent blockhash must be 32 bytes"
    );

    let metadata = meta
        .map(|meta| normalize_metadata(meta, info.is_vote, &accounts))
        .transpose()?;

    Ok(NormalizedTransaction {
        txn_index: u64_to_i32(info.index, "transaction index")?,
        primary_signature,
        other_signatures,
        version,
        recent_blockhash: Some(bytes_to_base58(&message.recent_blockhash)),
        succeeded: meta.map(|meta| meta.err.is_none()),
        fee_lamports: meta
            .map(|meta| u64_to_i64(meta.fee, "transaction fee"))
            .transpose()?,
        compute_units: meta
            .and_then(|meta| meta.compute_units_consumed)
            .map(|units| u64_to_i64(units, "compute units"))
            .transpose()?,
        metadata,
        accounts,
        instructions,
    })
}

fn normalize_accounts(
    message: &Message,
    meta: Option<&TransactionStatusMeta>,
) -> Result<Vec<NormalizedAccount>> {
    let static_count = message.account_keys.len();
    let header = message
        .header
        .as_ref()
        .context("transaction message is missing its header")?;
    let required_signatures = usize::try_from(header.num_required_signatures)
        .context("required signature count does not fit this platform")?;
    let readonly_signed = usize::try_from(header.num_readonly_signed_accounts)
        .context("readonly signed count does not fit this platform")?;
    let readonly_unsigned = usize::try_from(header.num_readonly_unsigned_accounts)
        .context("readonly unsigned count does not fit this platform")?;

    ensure!(
        required_signatures <= static_count,
        "message signer count exceeds static keys"
    );
    ensure!(
        readonly_signed <= required_signatures,
        "readonly signer count exceeds signer count"
    );
    ensure!(
        readonly_unsigned <= static_count.saturating_sub(required_signatures),
        "readonly unsigned count exceeds unsigned static keys"
    );

    let requested_writable = message
        .address_table_lookups
        .iter()
        .map(|lookup| lookup.writable_indexes.len())
        .sum::<usize>();
    let requested_readonly = message
        .address_table_lookups
        .iter()
        .map(|lookup| lookup.readonly_indexes.len())
        .sum::<usize>();

    let (loaded_writable, loaded_readonly) = match meta {
        Some(meta) => (
            meta.loaded_writable_addresses.as_slice(),
            meta.loaded_readonly_addresses.as_slice(),
        ),
        None => (&[][..], &[][..]),
    };
    ensure!(
        requested_writable == loaded_writable.len() && requested_readonly == loaded_readonly.len(),
        "address lookup table keys could not be completely resolved from transaction metadata"
    );

    let mut accounts =
        Vec::with_capacity(static_count + loaded_writable.len() + loaded_readonly.len());
    for (index, key) in message.account_keys.iter().enumerate() {
        let is_signer = index < required_signatures;
        let is_writable = if is_signer {
            index < required_signatures - readonly_signed
        } else {
            index < static_count - readonly_unsigned
        };
        accounts.push(NormalizedAccount {
            account_index: usize_to_i32(index, "static account index")?,
            pubkey: public_key_to_base58(key)?,
            key_source: AccountKeySource::Static,
            is_signer,
            is_writable,
        });
    }

    for key in loaded_writable {
        accounts.push(NormalizedAccount {
            account_index: usize_to_i32(accounts.len(), "loaded account index")?,
            pubkey: public_key_to_base58(key)?,
            key_source: AccountKeySource::LookupWritable,
            is_signer: false,
            is_writable: true,
        });
    }
    for key in loaded_readonly {
        accounts.push(NormalizedAccount {
            account_index: usize_to_i32(accounts.len(), "loaded account index")?,
            pubkey: public_key_to_base58(key)?,
            key_source: AccountKeySource::LookupReadonly,
            is_signer: false,
            is_writable: false,
        });
    }

    Ok(accounts)
}

fn normalize_metadata(
    meta: &TransactionStatusMeta,
    is_vote: bool,
    accounts: &[NormalizedAccount],
) -> Result<Value> {
    let inner_instructions: Vec<Value> = meta
        .inner_instructions
        .iter()
        .map(|group| {
            json!({
                "outer_index": group.index,
                "instructions": group.instructions.iter().enumerate().map(|(index, instruction)| json!({
                    "inner_index": index,
                    "program_id_index": instruction.program_id_index,
                    "account_indices": instruction.accounts,
                    "data_hex": bytes_to_hex(&instruction.data),
                    "stack_height": instruction.stack_height,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let token_balances =
        |balances: &[yellowstone_grpc_proto::solana::storage::confirmed_block::TokenBalance]| {
            balances
                .iter()
                .map(|balance| {
                    json!({
                        "account_index": balance.account_index,
                        "mint": balance.mint,
                        "owner": balance.owner,
                        "program_id": balance.program_id,
                        "amount": balance.ui_token_amount.as_ref().map(|amount| &amount.amount),
                        "decimals": balance.ui_token_amount.as_ref().map(|amount| amount.decimals),
                    })
                })
                .collect::<Vec<_>>()
        };
    let loaded_writable: Vec<&str> = accounts
        .iter()
        .filter(|account| account.key_source == AccountKeySource::LookupWritable)
        .map(|account| account.pubkey.as_str())
        .collect();
    let loaded_readonly: Vec<&str> = accounts
        .iter()
        .filter(|account| account.key_source == AccountKeySource::LookupReadonly)
        .map(|account| account.pubkey.as_str())
        .collect();
    let rewards: Vec<Value> = meta
        .rewards
        .iter()
        .map(|reward| {
            json!({
                "pubkey": reward.pubkey,
                "lamports": reward.lamports,
                "post_balance": reward.post_balance,
                "reward_type": reward.reward_type,
                "commission": reward.commission,
                "commission_bps": reward.commission_bps,
            })
        })
        .collect();
    let return_data = meta
        .return_data
        .as_ref()
        .map(|data| {
            Ok::<Value, anyhow::Error>(json!({
                "program_id": public_key_to_base58(&data.program_id)?,
                "data_hex": bytes_to_hex(&data.data),
            }))
        })
        .transpose()?;

    Ok(json!({
        "is_vote": is_vote,
        "error_bytes_hex": meta.err.as_ref().map(|error| bytes_to_hex(&error.err)),
        "fee_lamports": meta.fee,
        "pre_balances": meta.pre_balances,
        "post_balances": meta.post_balances,
        "inner_instructions_none": meta.inner_instructions_none,
        "inner_instructions": inner_instructions,
        "log_messages_none": meta.log_messages_none,
        "log_messages": if meta.log_messages_none { Value::Null } else { json!(meta.log_messages) },
        "pre_token_balances": token_balances(&meta.pre_token_balances),
        "post_token_balances": token_balances(&meta.post_token_balances),
        "rewards": rewards,
        "loaded_writable_addresses": loaded_writable,
        "loaded_readonly_addresses": loaded_readonly,
        "return_data_none": meta.return_data_none,
        "return_data": return_data,
        "compute_units_consumed": meta.compute_units_consumed,
        "cost_units": meta.cost_units,
    }))
}

fn signature_to_base58(signature: &[u8]) -> Result<String> {
    ensure!(signature.len() == 64, "Solana signature must be 64 bytes");
    Ok(bs58::encode(signature).into_string())
}

fn public_key_to_base58(public_key: &[u8]) -> Result<String> {
    ensure!(public_key.len() == 32, "Solana public key must be 32 bytes");
    Ok(bs58::encode(public_key).into_string())
}

fn bytes_to_base58(bytes: &[u8]) -> String {
    bs58::encode(bytes).into_string()
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn nonempty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn u64_to_i64(value: u64, field: &str) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("{field} exceeds PostgreSQL BIGINT range"))
}

fn u64_to_i32(value: u64, field: &str) -> Result<i32> {
    i32::try_from(value).with_context(|| format!("{field} exceeds PostgreSQL INTEGER range"))
}

fn u32_to_i32(value: u32, field: &str) -> Result<i32> {
    i32::try_from(value).with_context(|| format!("{field} exceeds PostgreSQL INTEGER range"))
}

fn usize_to_i32(value: usize, field: &str) -> Result<i32> {
    i32::try_from(value).with_context(|| format!("{field} exceeds PostgreSQL INTEGER range"))
}
