use anyhow::Result;
use dotenvy::dotenv;

mod config;
mod ingest;

use config::AppConfig;

use rustls::crypto::{CryptoProvider, ring::default_provider};

#[tokio::main]
async fn main() -> Result<()> {
    CryptoProvider::install_default(default_provider())
        .expect("Failed to install default CryptoProvider");
    // load the .env file
    dotenv().ok();

    // Load the Application Level config
    let config = AppConfig::from_env()?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "indexer=info".into()),
        )
        .init();

    ingest::grpc::Ingestor::run(&config).await?;
    Ok(())
}
