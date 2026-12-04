//! Finalized Solana JSON-RPC client used for historical backfill and gap repair.

use std::{
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Response, StatusCode, header::RETRY_AFTER};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    time::{Instant, sleep, sleep_until},
};

use crate::db::repository::{
    AccountKeySource, NormalizedAccount, NormalizedInstruction, NormalizedSlot,
    NormalizedTransaction,
};

const MAX_RPC_RETRIES: u32 = 5;
const MAX_GET_BLOCKS_RANGE: u64 = 500_000;
const MAX_IN_FLIGHT_RPC_REQUESTS: usize = 4;

#[derive(Debug, Clone)]
pub struct SolanaHttpRpc {
    endpoint: String,
    client: Client,
    next_request_id: std::sync::Arc<AtomicU64>,
    limiter: RpcRateLimiter,
}

#[derive(Debug, Clone)]
struct RpcRateLimiter {
    in_flight: Arc<Semaphore>,
    next_request_at: Arc<Mutex<Instant>>,
    minimum_interval: Duration,
}

impl RpcRateLimiter {
    fn new(requests_per_second: u32) -> Self {
        let minimum_interval = Duration::from_millis((1_000 / requests_per_second).max(1) as u64);
        Self {
            in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT_RPC_REQUESTS)),
            next_request_at: Arc::new(Mutex::new(Instant::now())),
            minimum_interval,
        }
    }

    async fn acquire(&self) -> Result<OwnedSemaphorePermit> {
        let permit = self
            .in_flight
            .clone()
            .acquire_owned()
            .await
            .context("HTTP RPC request limiter was closed")?;
        let mut next_request_at = self.next_request_at.lock().await;
        if *next_request_at > Instant::now() {
            sleep_until(*next_request_at).await;
        }
        *next_request_at = Instant::now() + self.minimum_interval;
        Ok(permit)
    }

    async fn defer_for(&self, delay: Duration) {
        let retry_not_before = Instant::now() + delay;
        let mut next_request_at = self.next_request_at.lock().await;
        if retry_not_before > *next_request_at {
            *next_request_at = retry_not_before;
        }
    }
}

impl SolanaHttpRpc {
    pub fn new(endpoint: impl Into<String>, requests_per_second: u32) -> Result<Self> {
        let endpoint = endpoint.into();
        ensure!(
            !endpoint.trim().is_empty(),
            "SOLANA_HTTP_URL cannot be empty"
        );
        ensure!(
            (1..=100).contains(&requests_per_second),
            "HTTP RPC requests_per_second must be between 1 and 100"
        );
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("building Solana HTTP RPC client")?;
        Ok(Self {
            endpoint,
            client,
            next_request_id: std::sync::Arc::new(AtomicU64::new(1)),
            limiter: RpcRateLimiter::new(requests_per_second),
        })
    }

    pub async fn finalized_slot(&self) -> Result<u64> {
        let result = self
            .call("getSlot", json!([{ "commitment": "finalized" }]))
            .await?;
        result
            .as_u64()
            .context("getSlot finalized result was not an unsigned integer")
    }

    pub async fn first_available_block(&self) -> Result<u64> {
        self.call("getFirstAvailableBlock", json!([]))
            .await?
            .as_u64()
            .context("getFirstAvailableBlock result was not an unsigned integer")
    }

    /// List produced slots in an inclusive range. Slots absent from this list
    /// are skipped slots, provided the RPC node has ledger history for the range.
    pub async fn blocks(&self, start_slot: u64, end_slot: u64) -> Result<Vec<u64>> {
        ensure!(
            end_slot >= start_slot,
            "getBlocks end slot precedes start slot"
        );
        ensure!(
            end_slot - start_slot <= MAX_GET_BLOCKS_RANGE,
            "getBlocks range exceeds Solana's 500,000-slot request limit"
        );
        let result = self
            .call(
                "getBlocks",
                json!([start_slot, end_slot, { "commitment": "finalized" }]),
            )
            .await?;
        let slots = result
            .as_array()
            .context("getBlocks result was not an array")?
            .iter()
            .map(|slot| {
                slot.as_u64()
                    .context("getBlocks returned a non-integer slot")
            })
            .collect::<Result<Vec<_>>>()?;

        let mut previous = None;
        for slot in &slots {
            ensure!(
                *slot >= start_slot && *slot <= end_slot,
                "getBlocks returned slot {slot} outside requested range"
            );
            ensure!(
                previous.is_none_or(|prior| *slot > prior),
                "getBlocks returned slots out of order or duplicated"
            );
            previous = Some(*slot);
        }
        Ok(slots)
    }

    pub async fn block(&self, slot: u64) -> Result<NormalizedSlot> {
        let result = self
            .call(
                "getBlock",
                json!([
                    slot,
                    {
                        "commitment": "finalized",
                        "encoding": "json",
                        "transactionDetails": "full",
                        "rewards": false,
                        "maxSupportedTransactionVersion": 1
                    }
                ]),
            )
            .await?;
        ensure!(
            !result.is_null(),
            "getBlock returned null for produced slot {slot}"
        );
        normalize_rpc_block(slot, &result)
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        for attempt in 0..=MAX_RPC_RETRIES {
            let permit = self.limiter.acquire().await?;
            let response = self.client.post(&self.endpoint).json(&request).send().await;
            drop(permit);
            match response {
                Ok(response) if is_retryable_status(response.status()) => {
                    let status = response.status();
                    if attempt == MAX_RPC_RETRIES {
                        bail!(
                            "Solana RPC {method} returned HTTP {status} after {MAX_RPC_RETRIES} retries"
                        );
                    }
                    let delay = response_retry_delay(&response, attempt);
                    self.limiter.defer_for(delay).await;
                    tracing::warn!(
                        %method,
                        %status,
                        attempt,
                        retry_after_ms = delay.as_millis(),
                        "transient Solana RPC HTTP status; backing off"
                    );
                    sleep(delay).await;
                    continue;
                }
                Ok(response) => {
                    let status = response.status();
                    let body: Value = response
                        .json()
                        .await
                        .with_context(|| format!("decoding {method} JSON-RPC response"))?;
                    if !status.is_success() {
                        bail!("Solana RPC {method} returned HTTP {status}: {body}");
                    }
                    if let Some(error) = body.get("error") {
                        let code = error.get("code").and_then(Value::as_i64);
                        let message = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown JSON-RPC error");
                        if attempt < MAX_RPC_RETRIES && retryable_rpc_error(code, message) {
                            let delay = retry_delay(attempt);
                            self.limiter.defer_for(delay).await;
                            tracing::warn!(%method, code, attempt, %message, retry_after_ms = delay.as_millis(), "transient Solana RPC error; backing off");
                            sleep(delay).await;
                            continue;
                        }
                        bail!("Solana RPC {method} failed (code {code:?}): {message}");
                    }
                    return body
                        .get("result")
                        .cloned()
                        .with_context(|| format!("Solana RPC {method} response had no result"));
                }
                Err(error) if attempt < MAX_RPC_RETRIES => {
                    let delay = retry_delay(attempt);
                    self.limiter.defer_for(delay).await;
                    tracing::warn!(%method, attempt, error = %error, retry_after_ms = delay.as_millis(), "Solana RPC transport error; backing off");
                    sleep(delay).await;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("Solana RPC {method} failed after {MAX_RPC_RETRIES} retries")
                    });
                }
            }
        }

        unreachable!("retry loop always returns or continues")
    }
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
}

fn retryable_rpc_error(code: Option<i64>, message: &str) -> bool {
    matches!(code, Some(-32005 | -32004 | -32002)) || {
        let message = message.to_ascii_lowercase();
        message.contains("rate limit")
            || message.contains("too many requests")
            || message.contains("temporarily unavailable")
            || message.contains("node is behind")
    }
}

fn retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(1_u64.saturating_mul(1_u64 << attempt.min(5))).min(Duration::from_secs(30))
}

fn response_retry_delay(response: &Response, attempt: u32) -> Duration {
    response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .parse::<u64>()
                .ok()
                .map(Duration::from_secs)
                .or_else(|| {
                    httpdate::parse_http_date(value)
                        .ok()
                        .and_then(|retry_at| retry_at.duration_since(SystemTime::now()).ok())
                })
        })
        .filter(|delay| !delay.is_zero())
        .unwrap_or_else(|| retry_delay(attempt))
}

fn normalize_rpc_block(requested_slot: u64, block: &Value) -> Result<NormalizedSlot> {
    let slot = u64_field(block, "parentSlot")?;
    let reported_slot = block
        .get("slot")
        .and_then(Value::as_u64)
        .unwrap_or(requested_slot);
    ensure!(
        reported_slot == requested_slot,
        "getBlock returned slot {reported_slot} for request {requested_slot}"
    );
    let parent_slot = i64::try_from(slot).context("parentSlot exceeds PostgreSQL BIGINT range")?;
    let blockhash = string_field(block, "blockhash")?.to_owned();
    ensure!(
        !blockhash.is_empty(),
        "getBlock returned empty blockhash for slot {requested_slot}"
    );
    let transactions = block
        .get("transactions")
        .and_then(Value::as_array)
        .context("getBlock full response is missing transactions")?
        .iter()
        .enumerate()
        .map(|(index, transaction)| normalize_rpc_transaction(index, transaction))
        .collect::<Result<Vec<_>>>()?;

    Ok(NormalizedSlot {
        slot: i64::try_from(requested_slot).context("slot exceeds PostgreSQL BIGINT range")?,
        parent_slot: Some(parent_slot),
        blockhash: Some(blockhash),
        block_time: block.get("blockTime").and_then(Value::as_i64),
        block_height: block
            .get("blockHeight")
            .and_then(Value::as_u64)
            .map(|height| {
                i64::try_from(height).context("blockHeight exceeds PostgreSQL BIGINT range")
            })
            .transpose()?,
        transactions,
    })
}

fn normalize_rpc_transaction(index: usize, entry: &Value) -> Result<NormalizedTransaction> {
    let index =
        i32::try_from(index).context("transaction index exceeds PostgreSQL INTEGER range")?;
    let transaction = entry
        .get("transaction")
        .context("block transaction is missing transaction field")?;
    let signatures = transaction
        .get("signatures")
        .and_then(Value::as_array)
        .context("transaction signatures are missing")?;
    ensure!(!signatures.is_empty(), "transaction has no signatures");
    let mut signature_strings = signatures
        .iter()
        .map(|signature| {
            let signature = signature.as_str().context("signature is not a string")?;
            let decoded = bs58::decode(signature)
                .into_vec()
                .context("invalid base58 signature")?;
            ensure!(decoded.len() == 64, "Solana signature must be 64 bytes");
            Ok(signature.to_owned())
        })
        .collect::<Result<Vec<_>>>()?;
    let message = transaction
        .get("message")
        .context("transaction message is missing")?;
    let static_keys = message
        .get("accountKeys")
        .and_then(Value::as_array)
        .context("transaction accountKeys are missing")?
        .iter()
        .map(|key| {
            let key = key.as_str().context("account key is not a string")?;
            let decoded = bs58::decode(key)
                .into_vec()
                .context("invalid base58 public key")?;
            ensure!(decoded.len() == 32, "Solana public key must be 32 bytes");
            Ok(key.to_owned())
        })
        .collect::<Result<Vec<_>>>()?;
    let header = message
        .get("header")
        .context("transaction message header is missing")?;
    let required = usize_field(header, "numRequiredSignatures")?;
    let readonly_signed = usize_field(header, "numReadonlySignedAccounts")?;
    let readonly_unsigned = usize_field(header, "numReadonlyUnsignedAccounts")?;
    ensure!(
        required <= static_keys.len(),
        "required signature count exceeds static accounts"
    );
    ensure!(
        readonly_signed <= required,
        "readonly signed count exceeds signature count"
    );
    ensure!(
        readonly_unsigned <= static_keys.len().saturating_sub(required),
        "readonly unsigned count exceeds unsigned account count"
    );

    let meta = entry.get("meta").filter(|meta| !meta.is_null());
    let loaded_addresses = meta.and_then(|meta| meta.get("loadedAddresses"));
    let loaded_writable =
        string_array(loaded_addresses.and_then(|addresses| addresses.get("writable")))?;
    let loaded_readonly =
        string_array(loaded_addresses.and_then(|addresses| addresses.get("readonly")))?;
    let lookup_counts = lookup_address_counts(message)?;
    ensure!(
        lookup_counts == (loaded_writable.len(), loaded_readonly.len()),
        "lookup table addresses are not fully resolved in transaction metadata"
    );

    let mut accounts =
        Vec::with_capacity(static_keys.len() + loaded_writable.len() + loaded_readonly.len());
    for (account_index, pubkey) in static_keys.iter().enumerate() {
        let is_signer = account_index < required;
        let is_writable = if is_signer {
            account_index < required - readonly_signed
        } else {
            account_index < static_keys.len() - readonly_unsigned
        };
        accounts.push(NormalizedAccount {
            account_index: usize_i32(account_index, "account index")?,
            pubkey: pubkey.clone(),
            key_source: AccountKeySource::Static,
            is_signer,
            is_writable,
        });
    }
    for pubkey in &loaded_writable {
        accounts.push(NormalizedAccount {
            account_index: usize_i32(accounts.len(), "loaded account index")?,
            pubkey: pubkey.clone(),
            key_source: AccountKeySource::LookupWritable,
            is_signer: false,
            is_writable: true,
        });
    }
    for pubkey in &loaded_readonly {
        accounts.push(NormalizedAccount {
            account_index: usize_i32(accounts.len(), "loaded account index")?,
            pubkey: pubkey.clone(),
            key_source: AccountKeySource::LookupReadonly,
            is_signer: false,
            is_writable: false,
        });
    }

    let top_instructions = message
        .get("instructions")
        .and_then(Value::as_array)
        .context("transaction message instructions are missing")?;
    let mut instructions = Vec::new();
    for (outer_index, instruction) in top_instructions.iter().enumerate() {
        instructions.push(normalize_rpc_instruction(
            instruction,
            usize_i32(outer_index, "outer instruction index")?,
            None,
            Some(1),
        )?);
    }
    if let Some(groups) = meta
        .and_then(|meta| meta.get("innerInstructions"))
        .and_then(Value::as_array)
    {
        for group in groups {
            let outer_index = i32_field(group, "index")?;
            ensure!(
                outer_index >= 0 && (outer_index as usize) < top_instructions.len(),
                "inner instruction parent index is outside top-level instructions"
            );
            let inner = group
                .get("instructions")
                .and_then(Value::as_array)
                .context("inner instruction group is missing instructions")?;
            for (inner_index, instruction) in inner.iter().enumerate() {
                let stack_height = instruction
                    .get("stackHeight")
                    .and_then(Value::as_i64)
                    .map(|height| i32::try_from(height).context("stack height exceeds INTEGER"))
                    .transpose()?;
                instructions.push(normalize_rpc_instruction(
                    instruction,
                    outer_index,
                    Some(usize_i32(inner_index, "inner instruction index")?),
                    stack_height,
                )?);
            }
        }
    }

    let version = match entry.get("version") {
        Some(Value::String(version)) => version.clone(),
        Some(Value::Number(version)) => version.to_string(),
        None => "legacy".to_owned(),
        _ => bail!("unsupported transaction version value"),
    };
    let recent_blockhash = string_field(message, "recentBlockhash")?.to_owned();
    let decoded_blockhash = bs58::decode(&recent_blockhash)
        .into_vec()
        .context("invalid recentBlockhash")?;
    ensure!(
        decoded_blockhash.len() == 32,
        "recent blockhash must be 32 bytes"
    );

    let metadata =
        meta.map(|meta| normalize_rpc_metadata(meta, &loaded_writable, &loaded_readonly));
    let succeeded = meta.map(|meta| meta.get("err").is_none_or(Value::is_null));
    let fee_lamports = meta
        .and_then(|meta| meta.get("fee"))
        .map(|fee| u64_i64(fee.as_u64().context("fee is not unsigned integer")?, "fee"))
        .transpose()?;
    let compute_units = meta
        .and_then(|meta| meta.get("computeUnitsConsumed"))
        .and_then(Value::as_u64)
        .map(|value| i64::try_from(value).context("compute units exceed BIGINT"))
        .transpose()?;

    Ok(NormalizedTransaction {
        txn_index: index,
        primary_signature: signature_strings.remove(0),
        other_signatures: signature_strings,
        version,
        recent_blockhash: Some(recent_blockhash),
        succeeded,
        fee_lamports,
        compute_units,
        metadata,
        accounts,
        instructions,
    })
}

fn normalize_rpc_instruction(
    instruction: &Value,
    outer_index: i32,
    inner_index: Option<i32>,
    stack_height: Option<i32>,
) -> Result<NormalizedInstruction> {
    let program_id_index = i32_field(instruction, "programIdIndex")?;
    let account_indices = instruction
        .get("accounts")
        .and_then(Value::as_array)
        .context("compiled instruction accounts are missing")?
        .iter()
        .map(|index| {
            index
                .as_u64()
                .context("compiled instruction account index is not unsigned")
                .and_then(|index| i32::try_from(index).context("account index exceeds INTEGER"))
        })
        .collect::<Result<Vec<_>>>()?;
    let encoded_data = string_field(instruction, "data")?;
    let data = bs58::decode(encoded_data)
        .into_vec()
        .context("decoding base58 instruction data")?;

    Ok(NormalizedInstruction {
        outer_index,
        inner_index,
        stack_height,
        program_id_index,
        data,
        account_indices,
    })
}

fn normalize_rpc_metadata(
    meta: &Value,
    loaded_writable: &[String],
    loaded_readonly: &[String],
) -> Value {
    let logs = meta.get("logMessages").filter(|value| !value.is_null());
    let inner = meta
        .get("innerInstructions")
        .filter(|value| !value.is_null());
    json!({
        "error": meta.get("err").cloned().unwrap_or(Value::Null),
        "fee_lamports": meta.get("fee").cloned().unwrap_or(Value::Null),
        "pre_balances": meta.get("preBalances").cloned().unwrap_or(Value::Null),
        "post_balances": meta.get("postBalances").cloned().unwrap_or(Value::Null),
        "inner_instructions_none": inner.is_none(),
        "inner_instructions": inner.cloned().unwrap_or(Value::Null),
        "log_messages_none": logs.is_none(),
        "log_messages": logs.cloned().unwrap_or(Value::Null),
        "pre_token_balances": meta.get("preTokenBalances").cloned().unwrap_or(Value::Null),
        "post_token_balances": meta.get("postTokenBalances").cloned().unwrap_or(Value::Null),
        "rewards": meta.get("rewards").cloned().unwrap_or(Value::Null),
        "loaded_writable_addresses": loaded_writable,
        "loaded_readonly_addresses": loaded_readonly,
        "return_data_none": meta.get("returnData").is_none_or(Value::is_null),
        "return_data": meta.get("returnData").cloned().unwrap_or(Value::Null),
        "compute_units_consumed": meta.get("computeUnitsConsumed").cloned().unwrap_or(Value::Null),
        "cost_units": meta.get("costUnits").cloned().unwrap_or(Value::Null),
    })
}

fn lookup_address_counts(message: &Value) -> Result<(usize, usize)> {
    let lookups = message
        .get("addressTableLookups")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut writable = 0_usize;
    let mut readonly = 0_usize;
    for lookup in lookups {
        writable = writable
            .checked_add(
                lookup
                    .get("writableIndexes")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len),
            )
            .context("lookup writable address count overflow")?;
        readonly = readonly
            .checked_add(
                lookup
                    .get("readonlyIndexes")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len),
            )
            .context("lookup readonly address count overflow")?;
    }
    Ok((writable, readonly))
}

fn string_array(value: Option<&Value>) -> Result<Vec<String>> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|value| {
            let key = value.as_str().context("loaded address is not a string")?;
            let decoded = bs58::decode(key)
                .into_vec()
                .context("invalid loaded address")?;
            ensure!(decoded.len() == 32, "loaded address must be 32 bytes");
            Ok(key.to_owned())
        })
        .collect()
}

fn string_field<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .with_context(|| format!("field {field} is missing or is not a string"))
}

fn u64_field(value: &Value, field: &str) -> Result<u64> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .with_context(|| format!("field {field} is missing or is not unsigned"))
}

fn i32_field(value: &Value, field: &str) -> Result<i32> {
    let value = value
        .get(field)
        .and_then(Value::as_u64)
        .with_context(|| format!("field {field} is missing or is not unsigned"))?;
    i32::try_from(value).with_context(|| format!("field {field} exceeds INTEGER range"))
}

fn usize_field(value: &Value, field: &str) -> Result<usize> {
    usize::try_from(u64_field(value, field)?)
        .with_context(|| format!("field {field} exceeds usize"))
}

fn usize_i32(value: usize, field: &str) -> Result<i32> {
    i32::try_from(value).with_context(|| format!("{field} exceeds INTEGER range"))
}

fn u64_i64(value: u64, field: &str) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("{field} exceeds BIGINT range"))
}
