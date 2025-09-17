use gas_provider_common::ProviderResult;
use sui_sdk_types::TransactionEffects;
use sui_transaction_builder::TransactionBuilder;

pub trait ParallelClient: Clone + Send + Sync {
    fn fill_gas_and_execute(
        &self,
        builder: TransactionBuilder,
    ) -> impl Future<Output = ProviderResult<TransactionEffects>>;
}
