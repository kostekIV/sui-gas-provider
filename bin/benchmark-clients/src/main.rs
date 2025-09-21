use std::sync::Arc;

use gas_provider_parallel::{Config, SyncClient};
use sui_graphql_client::Client;
use test_utils::{prepare_account, test_mixed_success_failure};

#[tokio::main]
pub async fn main() -> anyhow::Result<()> {
    env_logger::init();

    benchmark_sync_client().await;

    Ok(())
}

async fn benchmark_sync_client() {
    let (owner, pk) = prepare_account(5).await;
    let client = Arc::new(Client::new_localhost());

    let config = Config {
        max_concurrent_txs: 100,
        gas_budget: 10_000_000,
        initial_balance_per_coin: 1_000_000_000,
        max_gas_price: 1500,
    };

    let client = SyncClient::new(client, config, pk, owner).await.unwrap();

    let summary = test_mixed_success_failure(&client, 10_000, (2, 10)).await;

    println!("{summary}");
}
