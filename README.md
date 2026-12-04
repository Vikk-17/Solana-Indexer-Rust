# Solana Finalized Block Indexer

A Rust indexer that stores complete finalized Solana blocks in PostgreSQL. It
uses Yellowstone Geyser gRPC for current blocks and Solana HTTP JSON-RPC for
historical backfill and eventual gap repair. Diesel Async provides asynchronous
database access through a Deadpool connection pool.

The MVP focuses on durable ingestion and normalized storage. It does not yet
provide an HTTP API, decode program-specific instructions, or build account
state snapshots.

## Contents

- [Architecture](#architecture)
- [Decisions and guarantees](#decisions-and-guarantees)
- [Data model](#data-model)
- [Configuration](#configuration)
- [Local development](#local-development)
- [Docker build](#docker-build)
- [Pre-commit checks with prek](#pre-commit-checks-with-prek)
- [GitHub Actions](#github-actions)
- [Known limits](#known-limits)
- [Future scope](#future-scope)

## Architecture

Historical and live ingestion run as separate workers at the same time:

```text
                        ┌─ HTTP JSON-RPC history worker ─────┐
Solana finalized chain ─┤                                    ├─ PostgreSQL
                        └─ Yellowstone live worker ──────────┘
                                   │                          │
                                   └── live watermark         └── contiguous history checkpoint
```

### Historical HTTP worker

1. Reads the durable history checkpoint. On a new database, the configured
   `INDEXER_START_SLOT` establishes the beginning of the range.
2. Reads the current finalized head with `getSlot`.
3. Calls `getBlocks` in bounded ranges to enumerate slots that actually produced
   blocks.
4. Calls `getBlock` for each produced slot, with bounded concurrency, and stores
   the normalized full block.
5. Records ranges omitted by `getBlocks` as skipped slots, then advances the
   contiguous history checkpoint.
6. Repeats as the network head advances. It also repairs historical gaps left
   by a Yellowstone disconnect.

The worker only treats a missing slot as skipped when `getBlocks` proves there
was no produced block. A missing response or pruned ledger history is an error,
not a skipped slot. The HTTP provider must have historical data starting at the
indexer's next required slot.

### Yellowstone live worker

1. Opens a finalized full-block subscription as soon as the process starts; it
   does not wait for historical backfill to catch the moving mainnet head.
2. Persists every received block atomically and updates the live watermark.
3. Reconnects with backoff after a stream failure.

The current Yellowstone provider rejects block replay requests with
`blocks are not possible to replay`, so the subscription omits `from_slot` and
starts live-only. The HTTP worker fills history and any missed reconnect range.
The two workers may write the same slot; slot persistence is idempotent and
transactional.

### Progress tracking

There are two different progress values:

| Progress value | Meaning |
| --- | --- |
| `solana-finalized-blocks` checkpoint | Highest slot for which every slot from the configured start is complete or proven skipped. This is contiguous historical coverage. |
| `solana-live-blocks` watermark | Highest finalized slot received and stored by Yellowstone. This can be far ahead of the history checkpoint. |

If the live watermark is near the chain head while the history checkpoint is
far behind, live ingestion is working and the HTTP worker is still processing
older history. Filling the missing range lets the contiguous checkpoint jump
forward across already stored live slots.

## Decisions and guarantees

### Finalized blocks, not confirmed transactions

The indexer subscribes to complete finalized blocks. Finalized data avoids
building fork rollback behavior into the MVP. A complete block is the unit of
work, including blocks with zero transactions. Program filtering and decoding
can be added downstream without losing source data.

### Slot-oriented persistence

The natural idempotency boundary is a slot. Replaying a slot replaces its
transaction and child rows in one PostgreSQL transaction. A crash cannot leave
half of a slot's transactions committed. Database keys also enforce transaction
and instruction ordering constraints.

### Async Diesel with TLS support

The backend uses `diesel-async` with a Deadpool pool. Its PostgreSQL pool is
configured with a Rustls connector rather than the default no-TLS connection:

- Neon URLs can keep `sslmode=require&channel_binding=require`.
- Local PostgreSQL without TLS can use `sslmode=disable`.

The database URL controls whether the connector negotiates TLS.

### HTTP rate limiting and retries

All HTTP JSON-RPC methods share one process-wide request limiter. The default
`SOLANA_HTTP_REQUESTS_PER_SECOND=2` is conservative for shared endpoints. On
HTTP 429 and other retryable statuses, the client honors the `Retry-After`
header (seconds or HTTP date) and applies that delay to all queued requests.
When the server does not provide a delay, retries use exponential backoff.
In-flight requests are bounded as well.

Rate limiting reduces bursts; it cannot make an undersized endpoint fast enough
to process mainnet history. Use an archival RPC provider with capacity suitable
for the required slot range. Solana's shared public endpoints are rate-limited
and not intended for production backfill workloads. See the [Solana RPC
overview](https://solana.com/developers/docs/rpc).

### Shutdown and restart safety

Ctrl+C cancels the workers, including pending HTTP backfill requests. Each slot
is committed atomically, and both progress values are stored in PostgreSQL, so
restart resumes from persisted state. `INDEXER_START_SLOT` only establishes the
initial history boundary; changing it later does not rewind an existing
checkpoint.

## Data model

The Diesel migrations create:

- `indexed_slots`: slot status, parent slot, block hash/time/height, transaction
  count, and error information. `complete` means the full slot was stored;
  `skipped` means the slot produced no block.
- `transactions`: transaction order, primary and additional signatures,
  transaction version, recent block hash, execution result, fee, compute usage,
  and optional metadata JSON.
- `transaction_accounts`: resolved ordered account keys and signer/writable
  flags, including address lookup table keys.
- `instructions`: ordered compiled top-level and inner instruction data.
- `instruction_accounts`: ordered instruction account references.
- `indexer_checkpoints`: durable history checkpoint and live watermark.

Instruction data is stored as raw bytes. Metadata such as logs, balances,
token-balance records, loaded addresses, and return data is retained as JSON
where the RPC source supplies it. Program IDs can be resolved through each
transaction's account list and `program_id_index`.

## Configuration

Copy `.env.example` to `.env`, then fill in the RPC endpoint and credentials.
Never commit `.env` or paste a database/RPC URL containing credentials into an
issue or chat.

| Variable | Required | Description |
| --- | --- | --- |
| `DATABASE_URL` | Yes | PostgreSQL URL. Use Neon TLS parameters for Neon; use `sslmode=disable` for local plaintext PostgreSQL. |
| `SOLANA_HTTP_URL` | Yes | HTTP JSON-RPC endpoint with `getBlocks`, `getBlock`, `getSlot`, and `getFirstAvailableBlock`, plus the needed history. |
| `SOLANA_HTTP_REQUESTS_PER_SECOND` | No | Shared HTTP request pace, default `2`, allowed `1`–`100`. Keep within provider limits. |
| `SOLANA_GRPC_URL` | Yes | Yellowstone gRPC endpoint for the same cluster as the HTTP endpoint. |
| `SOLANA_GRPC_TOKEN` | No | Provider token if required. |
| `INDEXER_START_SLOT` | Yes | First slot to index on a fresh database. Existing checkpoints are not reset by changing it. |
| `RUST_LOG` | No | Tracing filter, for example `indexer=debug`; default is `indexer=info`. |

Example local database URL:

```dotenv
DATABASE_URL=postgres://indexer:password@localhost:5432/indexer_db?sslmode=disable
```

Example Neon URL format (use the actual URL from the Neon console):

```dotenv
DATABASE_URL=postgres://USER:PASSWORD@HOST/DBNAME?sslmode=require&channel_binding=require
```

## Local development

### Prerequisites

- Rust stable and Cargo
- Docker Compose
- Diesel CLI for PostgreSQL migrations
- `clang`, `mold`, `libpq-dev`, and `pkg-config` for the repository's Linux
  linker/build configuration
- A Yellowstone gRPC endpoint and an HTTP RPC endpoint with appropriate
  historical access

Install Diesel CLI if needed:

```sh
cargo install diesel_cli --no-default-features --features postgres
```

### Start PostgreSQL and pgAdmin

The existing [docker-compose.yml](docker-compose.yml) provides PostgreSQL 17
and pgAdmin for local development:

```sh
docker compose up -d postgres pgadmin
```

The local PostgreSQL database is `indexer_db`, with development credentials
`indexer` / `password`, exposed on port `5432`. pgAdmin is available at
`http://localhost:5050` with the development login configured in Compose. In
pgAdmin, connect to the database host `postgres` when pgAdmin itself is running
in Compose. Do not reuse these development credentials in a deployed system.

### Apply migrations and run

For the Compose database, set `DATABASE_URL` to the local URL from the example.
Then:

```sh
diesel migration run
cargo fmt --all -- --check
cargo check --all-targets
cargo run
```

The app itself does not apply migrations at startup. Apply migrations before
starting a new database. To use Neon instead, set `DATABASE_URL` to the Neon
connection string and run the same migration command against that database.

## Docker build

The root [Dockerfile](Dockerfile) is a multi-stage build. It compiles a release
binary in a Rust builder image with the native linker dependencies, then copies
the binary into a smaller Debian runtime image. It runs as a non-root user and
does not copy `.env` into the image. Migrations remain a separate operator step.

Build and run the image:

```sh
docker build -t solana-indexer:local .
docker run --rm --env-file .env \
  --add-host=host.docker.internal:host-gateway \
  -e DATABASE_URL='postgres://indexer:password@host.docker.internal:5432/indexer_db?sslmode=disable' \
  solana-indexer:local
```

The `host.docker.internal` mapping lets the container reach PostgreSQL exposed
by Compose on the host. If the indexer is added as a Compose service later, it
should connect to the database service name `postgres` instead of `localhost`.
The Docker image does not contain Diesel CLI and does not run migrations.

## Pre-commit checks with prek

The existing [prek.toml](prek.toml) config runs formatting, dependency audit,
tests, and a Cargo check for Rust changes. Install the tools if needed:

```sh
cargo install prek
cargo install cargo-audit
prek install
prek run --all-files
```

`cargo audit` checks the locked dependency graph against the RustSec advisory
database. The audit requires network access and may need dependency updates if
an advisory affects a locked crate.

## GitHub Actions

The [CI workflow](.github/workflows/ci.yaml) runs for pushes and pull requests
to `main`. It:

1. Installs Rust stable and caches Cargo artifacts.
2. Installs the native linker and PostgreSQL development dependencies required
   by `.cargo/config.toml` and Diesel.
3. Checks formatting, compiles all targets, and runs `cargo test`.
4. Builds the Docker image without publishing it.

The workflow does not connect to Neon, access production RPC credentials, push
an image, or deploy the service. Those steps can be added later with protected
GitHub secrets and a deliberate release process.

## Known limits

- Historical backfill speed depends on the HTTP provider's archive coverage,
  response size, and rate limits.
- The live worker is live-only because the configured Yellowstone provider
  rejects replay. A long disconnect is eventually repaired by HTTP backfill;
  it may take time if historical ingestion is rate-limited.
- An out-of-date history checkpoint does not mean live ingestion stopped. Check
  the separate `solana-live-blocks` watermark and the recent live-slot rows.
- There is no query API, health endpoint, metrics exporter, alerting, or
  program-specific decoding yet.
- The current data model stores transaction execution details, not historical
  account state at arbitrary slots.

## Future scope

### API and serving layer

- Add a read-only HTTP API, likely with Axum, for slots, signatures,
  transactions, accounts, and instructions.
- Add cursor-based pagination and filters by slot, signature, account, and
  program ID.
- Add health/readiness endpoints and clearly separate API health from indexing
  lag.
- Define stable response models and API versioning before exposing the service
  externally.

### Indexing and data

- Decode selected programs and expose typed instruction/event tables.
- Add SPL Token transfers, mint/burn events, and CPI-aware token activity.
- Add account-state snapshots or an account update pipeline if the product
  needs state-at-slot queries.
- Consider compression/partitioning and retention after measuring real query
  and storage patterns.

### Operations and performance

- Add metrics for HTTP 429s, request latency, backfill checkpoint, live
  watermark, and lag from the finalized head.
- Add bounded batch persistence or tuned concurrency based on database and RPC
  measurements.
- Add provider failover and alerting for persistent gaps or stale streams.
- Add Docker Compose app/migration profiles and an image publishing/release
  workflow when deployment requirements are known.
- Evaluate caching only after API/query patterns exist; it is not part of the
  ingestion MVP.
