use sui_sdk_types::TransactionEffects;
use sui_transaction_builder::TransactionBuilder;

use crate::ProviderError;

#[derive(Debug)]
pub enum ClientResult {
    Ok(TransactionEffects),
    Recoverable(ProviderError),
    Unrecoverable(ProviderError),
}

pub trait ParallelClient: Clone + Send + Sync {
    fn fill_gas_and_execute(
        &self,
        builder: TransactionBuilder,
    ) -> impl Future<Output = ClientResult>;
}
