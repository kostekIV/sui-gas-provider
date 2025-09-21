//! Gas coin pool management for concurrent Sui blockchain transactions.

use gas_provider_common::Balance;
use sui_sdk_types::ObjectReference;

mod sync;
mod tx_helpers;

pub use sync::PoolClient;

/// Gas pool configuration.
///
/// All balance values are in MIST (1 SUI = 1e9 MIST).
#[derive(Clone)]
pub struct Config {
    /// Number of gas coins in the pool.
    ///
    /// Determines maximum concurrent transactions.
    pub max_concurrent_txs: usize,

    /// Maximum gas units per transaction.
    ///
    /// Coins with balance below this value are replaced after use.
    pub gas_budget: Balance,

    /// Initial balance for newly created coins in MIST.
    pub initial_balance_per_coin: Balance,

    /// Maximum gas price in MIST per gas unit.
    ///
    /// Transactions fail if network price exceeds this value.
    pub max_gas_price: Balance,
}

/// Gas coin with balance and object reference.
#[derive(Clone, Debug)]
pub struct Coin {
    /// On-chain object reference (ID, version, digest).
    pub reference: ObjectReference,

    /// Remaining balance in MIST.
    pub balance: Balance,
}
