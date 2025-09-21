use std::future::Future;

use sui_sdk_types::TransactionEffects;
use sui_transaction_builder::TransactionBuilder;

use crate::ProviderError;

/// Result of a transaction execution attempt.
///
/// Distinguishes between successful execution, temporary failures that can be
/// retried, and permanent failures that indicate the client can no longer
/// operate.
#[derive(Debug)]
pub enum ClientResult {
    /// Transaction executed successfully with effects.
    Ok(TransactionEffects),

    /// Temporary failure that may succeed on retry.
    ///
    /// Examples: network timeout, coin temporarily unavailable, gas price
    /// spike.
    Recoverable(ProviderError),

    /// Permanent failure indicating the client cannot continue.
    ///
    /// Occurs when the coin pool cannot be maintained due to insufficient funds
    /// or repeated coin creation failures. The client should not be used after
    /// receiving this error.
    Unrecoverable(ProviderError),
}

/// Interface for gas providers that execute transactions in parallel.
///
/// Implementations manage gas coins and handle transaction submission with
/// automatic gas allocation and error recovery.
pub trait ParallelClient: Clone + Send + Sync {
    /// Executes a transaction with automatic gas management.
    ///
    /// Allocates gas from the provider's pool, submits the transaction,
    /// and handles coin replenishment if needed. The implementation determines
    /// whether failures are recoverable based on the underlying error.
    fn fill_gas_and_execute(
        &self,
        builder: TransactionBuilder,
    ) -> impl Future<Output = ClientResult>;
}
