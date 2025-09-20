use gas_provider_common::ProviderError;
use sui_sdk_types::TransactionEffects;
use sui_transaction_builder::TransactionBuilder;

#[derive(Debug)]
pub enum ClientError {
    Recoverable(ProviderError),
    Unrecoverable(String),
}

impl From<ProviderError> for ClientError {
    fn from(err: ProviderError) -> Self {
        ClientError::Recoverable(err)
    }
}

pub trait ParallelClient: Clone + Send + Sync {
    fn fill_gas_and_execute(
        &self,
        builder: TransactionBuilder,
    ) -> impl Future<Output = Result<TransactionEffects, ClientError>>;
}
