use std::env;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub database_url: String,
    pub grpc_endpoint: String,
    pub grpc_token: String,
    pub http_rpc_url: String,
    pub http_requests_per_second: u32,
    pub start_slot: i64,
}

impl AppConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let database_url = env::var("DATABASE_URL")?;
        let grpc_endpoint = env::var("SOLANA_GRPC_URL")?;
        let grpc_token = env::var("SOLANA_GRPC_TOKEN").unwrap_or_default();
        let http_rpc_url = env::var("SOLANA_HTTP_URL")?;
        let http_requests_per_second = env::var("SOLANA_HTTP_REQUESTS_PER_SECOND")
            .unwrap_or_else(|_| "2".to_owned())
            .parse::<u32>()?;
        let start_slot: i64 = env::var("INDEXER_START_SLOT")?.parse()?;

        anyhow::ensure!(
            !database_url.trim().is_empty(),
            "DATABASE_URL cannot be empty"
        );
        anyhow::ensure!(
            !grpc_endpoint.trim().is_empty(),
            "SOLANA_GRPC_URL cannot be empty"
        );
        anyhow::ensure!(
            !http_rpc_url.trim().is_empty(),
            "SOLANA_HTTP_URL cannot be empty"
        );
        anyhow::ensure!(start_slot >= 0, "INDEXER_START_SLOT cannot be negative");
        anyhow::ensure!(
            (1..=100).contains(&http_requests_per_second),
            "SOLANA_HTTP_REQUESTS_PER_SECOND must be between 1 and 100"
        );
        Ok(Self {
            database_url,
            grpc_endpoint,
            grpc_token,
            http_rpc_url,
            http_requests_per_second,
            start_slot,
        })
    }
}
