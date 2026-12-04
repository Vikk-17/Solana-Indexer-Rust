use anyhow::Result;
use dotenvy::dotenv;
use rustls::crypto::{CryptoProvider, ring::default_provider};
use tokio_util::sync::CancellationToken;

mod config;
mod db;
mod ingest;
mod schema;
use config::AppConfig;
use db::repository::Database;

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

    let database = Database::connect(&config.database_url).await?;

    let cancellation = CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let mut pipeline =
        tokio::spawn(
            async move { ingest::pipeline::run(config, database, task_cancellation).await },
        );

    tokio::select! {
        signal = tokio::signal::ctrl_c() => {
            signal?;
            tracing::info!("shutdown signal received");
            cancellation.cancel();
            pipeline.await??;
        }
        result = &mut pipeline => result??,
    }
    Ok(())
}
