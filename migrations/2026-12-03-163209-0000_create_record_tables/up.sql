CREATE TABLE indexed_slots (
    slot                BIGINT PRIMARY KEY CHECK (slot >= 0),
    parent_slot         BIGINT CHECK (parent_slot >= 0),
    blockhash           TEXT,
    block_time          BIGINT,
    block_height        BIGINT,
    txn_count           INTEGER CHECK (txn_count >= 0),
    status              TEXT NOT NULL
                        CHECK (status IN ('pending', 'complete', 'skipped', 'failed')),
    error               TEXT,
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),

    CHECK (status <> 'complete' OR txn_count IS NOT NULL)
);

CREATE TABLE transactions (
    id                  BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    slot                BIGINT NOT NULL REFERENCES indexed_slots(slot),
    txn_index           INTEGER NOT NULL CHECK (txn_index >= 0),
    primary_signature   TEXT NOT NULL UNIQUE,
    other_signature     TEXT[] NOT NULL DEFAULT '{}',
    version             TEXT NOT NULL,
    recent_blockhash    TEXT,
    succeeded           BOOLEAN,    -- NULL when executed metadata is unavailable
    fee_lamports        BIGINT CHECK(fee_lamports >= 0),
    compute_units       BIGINT CHECK(compute_units >= 0),
    metadata            JSONB,      -- Optional normalized metadata, including logs/balances

    -- Idempotency at database level
    -- Can combine with INSERT .. ON CONFLICT .. DO NOTHING
    UNIQUE (slot, txn_index),
    UNIQUE (id, slot)
);

CREATE TABLE transaction_accounts (
    transaction_id      BIGINT NOT NULL REFERENCES transactions(id) ON DELETE CASCADE,
    account_index       INTEGER NOT NULL CHECK (account_index >= 0),
    pubkey              TEXT NOT NULL,
    key_source          TEXT NOT NULL
                        CHECK (key_source IN (
                            'static',
                            'lookup_writable',
                            'lookup_readonly'
                        )),
    is_signer           BOOLEAN NOT NULL,
    is_writable         BOOLEAN NOT NULL,

    PRIMARY KEY (transaction_id, account_index)
);

CREATE TABLE instructions (
    id                  BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    transaction_id      BIGINT NOT NULL REFERENCES transactions(id) ON DELETE CASCADE,
    outer_index         INTEGER NOT NULL CHECK (outer_index >= 0),
    inner_index         INTEGER CHECK (inner_index >= 0),
    stack_height        INTEGER CHECK (stack_height >= 1),
    program_id_index    INTEGER NOT NULL CHECK (program_id_index >= 0),
    data                BYTEA NOT NULL,

    -- Lets the instruction's program index be checked against its transaction keys.
    UNIQUE (id, transaction_id),

    --delays its validation check until the end of the database transaction
    FOREIGN KEY (transaction_id, program_id_index)
        REFERENCES transaction_accounts(transaction_id, account_index)
        DEFERRABLE INITIALLY DEFERRED
);

-- One top-level instruction at each outer index.
CREATE UNIQUE INDEX instructions_top_level_order
    ON instructions (transaction_id, outer_index)
    WHERE inner_index IS NULL;

-- Inner instructions are ordered within their top-level instruction.
CREATE UNIQUE INDEX instructions_inner_order
    ON instructions (transaction_id, outer_index, inner_index)
    WHERE inner_index IS NOT NULL;

CREATE TABLE instruction_accounts (
    instruction_id      BIGINT NOT NULL,
    transaction_id      BIGINT NOT NULL,
    account_position    INTEGER NOT NULL CHECK (account_position >= 0),
    account_index       INTEGER NOT NULL CHECK (account_index >= 0),

    PRIMARY KEY (instruction_id, account_position),
    FOREIGN KEY (instruction_id, transaction_id)
        REFERENCES instructions(id, transaction_id) ON DELETE CASCADE,
    FOREIGN KEY (transaction_id, account_index)
        REFERENCES transaction_accounts(transaction_id, account_index)
        DEFERRABLE INITIALLY DEFERRED
);

CREATE TABLE indexer_checkpoints (
    pipeline_name           TEXT PRIMARY KEY,
    last_completed_slot     BIGINT CHECK (last_completed_slot >= 0),
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX transactions_by_slot
    ON transactions (slot, txn_index);

CREATE INDEX instructions_by_transaction
    ON instructions (transaction_id, outer_index, inner_index);

CREATE INDEX transaction_accounts_by_pubkey
    ON transaction_accounts (pubkey);
