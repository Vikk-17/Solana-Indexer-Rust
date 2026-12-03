use std::collections::HashMap;
// use tokio::time::{Duration, interval};

use crate::config::AppConfig;
use anyhow;
use futures::{sink::SinkExt, stream::StreamExt};
use yellowstone_grpc_client::{ClientTlsConfig, GeyserGrpcClient};
use yellowstone_grpc_proto::geyser::{SubscribeRequest, SubscribeRequestFilterTransactions};

pub struct Ingestor;

impl Ingestor {
    pub async fn run(config: &AppConfig) -> anyhow::Result<()> {
        // Build the client
        let tls_config = ClientTlsConfig::new().with_native_roots();

        let mut client = GeyserGrpcClient::build_from_shared(config.grpc_endpoint.clone())?
            .x_token(Some(config.grpc_token.clone()))?
            .tls_config(tls_config)?
            .connect()
            .await?;

        let mut transaction_filter = HashMap::new();
        transaction_filter.insert(
            "target_program".to_string(),
            SubscribeRequestFilterTransactions {
                account_include: vec![config.target_program_id.clone()],
                failed: Some(false),
                vote: Some(false),
                ..Default::default()
            },
        );
        let request = SubscribeRequest {
            transactions: transaction_filter,
            // see the CommitmLevel enum
            commitment: Some(1), // confirmed
            ..Default::default()
        };
        let (mut subscribe_tx, mut stream) = client.subscribe().await?;
        futures::try_join!(async move {
            // send request
            subscribe_tx.send(request).await?;
            // tick for 3 sec and ping
            // let mut timer = interval(Duration::from_secs(3));
            // let mut id = 0;
            //
            // loop {
            //     timer.tick().await;
            //     id +=1 ;
            //     add ping
            //     subscribe_tx.send(request)
            // }
            Ok::<(), anyhow::Error>(())
        })?;
        // subscribe_tx.send(request).await?;
        Ok(())
    }
}
