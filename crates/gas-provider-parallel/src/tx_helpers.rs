use std::{sync::Arc, time::Duration};

use gas_provider_common::{Balance, ProviderError, ProviderResult};
use gas_provider_core::ProviderCore;
use log::{debug, error, info};
use sui_crypto::SuiSigner;
use sui_graphql_client::Client;
use sui_sdk_types::{
    Address, Argument, ChangedObject, Digest, ExecutionStatus, IdOperation, ObjectIn, ObjectOut,
    ObjectReference, ObjectReferenceWithOwner, TransactionEffects,
};
use sui_transaction_builder::{Serialized, TransactionBuilder, unresolved::Input};
use tokio::time::sleep;

use crate::Coin;

const LOG_TARGET: &str = "gas_provider::tx_helpers";

fn budget_for_create_coins_with_balance(coins_created: u64) -> u64 {
    let base_cost = 1_000;
    let safety_overhead_percentage = 5;
    let split_cost = 2_000 + (coins_created * 10_000);
    let transfer_cost = coins_created * 1_000;

    (base_cost + split_cost + transfer_cost) * 1_000 * (safety_overhead_percentage + 100) / 100
}

pub async fn wait_for_tx(client: &Client, digest: Digest) -> ProviderResult<()> {
    let mut poll_count = 0;

    while client.transaction(digest).await?.is_none() {
        poll_count += 1;
        sleep(Duration::from_millis(100)).await;
    }

    debug!(
        target: LOG_TARGET,
        "Transaction {} finalized after {} polls", digest, poll_count
    );

    Ok(())
}

pub fn get_gas_object_from_effects(gas: Coin, effects: &TransactionEffects) -> Coin {
    let reference = match effects {
        TransactionEffects::V1(effects) => effects.gas_object.clone(),
        TransactionEffects::V2(effects) => {
            let gas_object = &effects.changed_objects[effects.gas_object_index.unwrap() as usize];
            get_object_from_change(gas_object)
        },
    };

    Coin {
        balance: (gas.balance as i128 - effects.gas_summary().net_gas_usage() as i128) as u64,
        reference: reference.reference,
    }
}

fn get_object_from_change(change: &ChangedObject) -> ObjectReferenceWithOwner {
    let (digest, owner) = match change.output_state {
        ObjectOut::ObjectWrite { digest, owner } => (digest, owner),
        _ => panic!("Unexpected object output state"),
    };

    let version = match change.input_state {
        ObjectIn::Exist { version, .. } => version + 1,
        _ => 1,
    };

    ObjectReferenceWithOwner {
        reference: ObjectReference::new(change.object_id, version, digest),
        owner,
    }
}

pub async fn create_coins_with_balance(
    client: &Arc<Client>,
    provider: &ProviderCore,
    balance: Balance,
    coin_count: usize,
    coin_owner: Address,
    signer: &impl SuiSigner,
    exclude: Option<Vec<Address>>,
) -> ProviderResult<Vec<Coin>> {
    info!(
        target: LOG_TARGET,
        "Creating {} coins with {} balance each for {}",
        coin_count, balance, coin_owner
    );

    let budget = budget_for_create_coins_with_balance(coin_count as u64 + 1);
    let total_needed = (coin_count as u64 * balance) + budget;

    let source_coins = provider
        .get_gas_payment_for(coin_owner, total_needed, exclude)
        .await?;

    let mut builder = TransactionBuilder::new();
    let mut gas_objects = vec![];

    for coin_id in &source_coins {
        let coin_object =
            client
                .object(*coin_id, None)
                .await?
                .ok_or(ProviderError::ObjectNotFound {
                    object_id: *coin_id,
                })?;

        gas_objects.push(Input::from(&coin_object).with_owned_kind());
    }

    let reference_gas_price = client
        .reference_gas_price(None)
        .await?
        .ok_or(ProviderError::ReferenceGasPriceUnavailable)?;

    builder.add_gas_objects(gas_objects);
    builder.set_gas_price(reference_gas_price);

    let gas_coin = builder.gas();
    let amounts: Vec<_> = (0..coin_count)
        .map(|_| builder.input(Serialized(&balance)))
        .collect();

    let split_result = builder.split_coins(gas_coin, amounts);

    let new_coins = match split_result {
        Argument::Result(_) => (0..coin_count)
            .map(|i| split_result.nested(i as u16).unwrap())
            .collect(),
        _ => {
            return Err(ProviderError::TransactionBuildError(
                "Split did not return result".to_string(),
            ));
        },
    };

    let recipient = builder.input(Serialized(&coin_owner));
    builder.transfer_objects(new_coins, recipient);

    builder.set_gas_budget(budget);
    builder.set_sender(coin_owner);

    let transaction = builder.finish().map_err(|e| {
        error!(target: LOG_TARGET, "Failed to build transaction: {}", e);
        ProviderError::TransactionBuildError(e.to_string())
    })?;

    let signature = signer.sign_transaction(&transaction).map_err(|e| {
        error!(target: LOG_TARGET, "Failed to sign transaction: {}", e);
        ProviderError::TransactionSigningError(e.to_string())
    })?;

    let effects = client
        .execute_tx(vec![signature], &transaction)
        .await?
        .ok_or(ProviderError::TransactionExecutionFailed)?;

    if effects.status() != &ExecutionStatus::Success {
        error!(
            target: LOG_TARGET,
            "Transaction failed with status: {:?}", effects.status()
        );

        return Err(ProviderError::TransactionExecutionFailed);
    }

    wait_for_tx(client, transaction.digest()).await?;

    let mut created_coins = extract_created_coins(effects);

    if created_coins.len() != coin_count {
        return Err(ProviderError::Custom(format!(
            "Expected {} coins, created {}",
            coin_count,
            created_coins.len()
        )));
    }

    for coin in &mut created_coins {
        let obj = client
            .object(*coin.reference.object_id(), None)
            .await?
            .ok_or(ProviderError::ObjectNotFound {
                object_id: *coin.reference.object_id(),
            })?;

        coin.reference = ObjectReference::new(obj.object_id(), obj.version(), obj.digest());
    }

    let result = created_coins
        .into_iter()
        .map(|c| Coin {
            reference: c.reference,
            balance,
        })
        .collect();

    info!(target: LOG_TARGET, "Successfully created {} coins", coin_count);

    Ok(result)
}

fn extract_created_coins(effects: TransactionEffects) -> Vec<ObjectReferenceWithOwner> {
    match effects {
        TransactionEffects::V1(effects) => effects.created,
        TransactionEffects::V2(effects) => effects
            .changed_objects
            .into_iter()
            .filter(|changed| changed.id_operation == IdOperation::Created)
            .map(|changed| get_object_from_change(&changed))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gas_provider_core::ProviderCore;
    use sui_crypto::secp256k1::Secp256k1PrivateKey;
    use sui_graphql_client::{Client, faucet::FaucetClient};
    use sui_sdk_types::Address;

    use crate::tx_helpers::create_coins_with_balance;

    async fn prepare_account(request_count: usize) -> (Address, Secp256k1PrivateKey) {
        let pk = Secp256k1PrivateKey::generate(rand::thread_rng());
        let address = pk.public_key().derive_address();
        let faucet = FaucetClient::local();

        for _ in 0..request_count {
            faucet.request(address).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(550)).await;
        }

        (address, pk)
    }

    #[tokio::test]
    async fn test_create_coins() {
        let _ = env_logger::builder().is_test(true).try_init();

        let (owner, pk) = prepare_account(3).await;
        let client = Arc::new(Client::new_localhost());
        let provider = ProviderCore::new(client.clone());

        let coins = create_coins_with_balance(&client, &provider, 100, 10, owner, &pk, None)
            .await
            .expect("Failed to create coins");

        assert_eq!(coins.len(), 10);
    }
}
