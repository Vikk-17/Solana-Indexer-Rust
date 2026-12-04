// @generated automatically by Diesel CLI.

diesel::table! {
    indexed_slots (slot) {
        slot -> Int8,
        parent_slot -> Nullable<Int8>,
        blockhash -> Nullable<Text>,
        block_time -> Nullable<Int8>,
        block_height -> Nullable<Int8>,
        txn_count -> Nullable<Int4>,
        status -> Text,
        error -> Nullable<Text>,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    indexer_checkpoints (pipeline_name) {
        pipeline_name -> Text,
        last_completed_slot -> Nullable<Int8>,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    instruction_accounts (instruction_id, account_position) {
        instruction_id -> Int8,
        transaction_id -> Int8,
        account_position -> Int4,
        account_index -> Int4,
    }
}

diesel::table! {
    instructions (id) {
        id -> Int8,
        transaction_id -> Int8,
        outer_index -> Int4,
        inner_index -> Nullable<Int4>,
        stack_height -> Nullable<Int4>,
        program_id_index -> Int4,
        data -> Bytea,
    }
}

diesel::table! {
    transaction_accounts (transaction_id, account_index) {
        transaction_id -> Int8,
        account_index -> Int4,
        pubkey -> Text,
        key_source -> Text,
        is_signer -> Bool,
        is_writable -> Bool,
    }
}

diesel::table! {
    transactions (id) {
        id -> Int8,
        slot -> Int8,
        txn_index -> Int4,
        primary_signature -> Text,
        other_signature -> Array<Nullable<Text>>,
        version -> Text,
        recent_blockhash -> Nullable<Text>,
        succeeded -> Nullable<Bool>,
        fee_lamports -> Nullable<Int8>,
        compute_units -> Nullable<Int8>,
        metadata -> Nullable<Jsonb>,
    }
}

diesel::joinable!(instructions -> transactions (transaction_id));
diesel::joinable!(transaction_accounts -> transactions (transaction_id));
diesel::joinable!(transactions -> indexed_slots (slot));

diesel::allow_tables_to_appear_in_same_query!(
    indexed_slots,
    indexer_checkpoints,
    instruction_accounts,
    instructions,
    transaction_accounts,
    transactions,
);
