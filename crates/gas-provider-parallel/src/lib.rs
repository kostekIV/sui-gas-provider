use gas_provider_common::Balance;
use sui_sdk_types::ObjectReference;

mod client;
mod sync;
mod tx_helpers;

pub use client::ParallelClient;
pub use sync::SyncClient;

#[derive(Clone)]
pub struct Config {
    pub max_concurrent_txs: usize,
    pub gas_budget: Balance,
    pub initial_balance_per_coin: Balance,
    pub max_gas_price: Balance,
}

#[derive(Clone, Debug)]
pub struct Coin {
    pub reference: ObjectReference,
    pub balance: Balance,
}
