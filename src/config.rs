use std::env;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub grpc_endpoint: String,
    pub grpc_token: String,
    pub target_program_id: String,
}

impl AppConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let grpc_endpoint = env::var("SOLANA_GRPC_URL")?;
        let grpc_token = env::var("SOLANA_GRPC_TOKEN").unwrap_or_default();
        let target_program_id = env::var("TARGET_PROGRAM_ID")?;

        anyhow::ensure!(
            !grpc_endpoint.trim().is_empty(),
            "SOLANA_GRPC_URL cannot be empty"
        );
        anyhow::ensure!(
            !target_program_id.trim().is_empty(),
            "TARGET_PROGRAM_ID cannot be empty"
        );

        Ok(Self {
            grpc_endpoint,
            grpc_token,
            target_program_id,
        })
    }
}
