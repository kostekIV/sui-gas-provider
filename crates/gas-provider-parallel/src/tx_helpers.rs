use std::{sync::Arc, time::Duration};

use gas_provider_common::{Balance, ProviderError, ProviderResult};
use gas_provider_core::ProviderCore;
use sui_crypto::SuiSigner;
use sui_graphql_client::Client;
use sui_sdk_types::{
    Address, Argument, ChangedObject, Digest, ExecutionStatus, IdOperation,
    ObjectReferenceWithOwner, TransactionEffects,
};
use sui_transaction_builder::{Serialized, TransactionBuilder, unresolved::Input};
use tokio::time::sleep;

fn budget_for_create_coins_with_balance(coins_created: u64) -> u64 {
    let base_cost = 1_000;
    let safety_overhead_percentage = 5;

    let split_cost = 2_000 + (coins_created * 10_000);
    let transfer_cost = coins_created * 1_000;

    (base_cost + split_cost + transfer_cost) * 1_000 * (safety_overhead_percentage + 100) / 100
}

pub async fn wait_for_tx(client: &Client, digest: Digest) {
    while client.transaction(digest).await.unwrap().is_none() {
        sleep(Duration::from_millis(100)).await;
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
) -> ProviderResult<Vec<Address>> {
    let budget = budget_for_create_coins_with_balance(coin_count as u64 + 1);

    let coins = provider
        .get_gas_payment_for(coin_owner, (coin_count as u64 * balance) + budget, exclude)
        .await?;

    let mut builder = TransactionBuilder::new();
    let mut gas_objects = vec![];

    for coin_id in coins {
        let coin_object = client
            .object(coin_id, None)
            .await?
            .ok_or(ProviderError::ObjectNotFound { object_id: coin_id })?;

        let coin_input: Input = (&coin_object).into();
        gas_objects.push(coin_input.with_owned_kind());
    }

    let reference_gas_price = client
        .reference_gas_price(None)
        .await?
        .ok_or(ProviderError::ReferenceGasPriceUnavailable)?;

    builder.add_gas_objects(gas_objects);
    builder.set_gas_price(reference_gas_price);

    let gas_coin = builder.gas();
    let split_result = split(&mut builder, gas_coin, balance, coin_count);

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

    transfer(&mut builder, new_coins, coin_owner);

    builder.set_gas_budget(budget);
    builder.set_sender(coin_owner);

    let transaction = builder
        .finish()
        .map_err(|e| ProviderError::TransactionBuildError(e.to_string()))?;

    let signature = signer
        .sign_transaction(&transaction)
        .map_err(|e| ProviderError::TransactionSigningError(e.to_string()))?;

    let effects = client
        .execute_tx(vec![signature], &transaction)
        .await?
        .ok_or(ProviderError::TransactionExecutionFailed)?;

    if effects.status() == &ExecutionStatus::Success {
        wait_for_tx(&client, effects.digest()).await;
    } else {
        panic!("{effects:?}")
    }

    let coins = get_coins_from_tx(effects);

    if coins.len() != coin_count {
        return Err(ProviderError::Custom(format!(
            "expected to create {coin_count} coins, created {}",
            coins.len()
        )));
    }

    Ok(coins)
}

fn split(
    builder: &mut TransactionBuilder,
    coin: Argument,
    balance: Balance,
    coin_count: usize,
) -> Argument {
    let amounts: Vec<_> = (0..coin_count)
        .map(|_| builder.input(Serialized(&balance)))
        .collect();

    builder.split_coins(coin, amounts)
}

fn transfer(builder: &mut TransactionBuilder, args: Vec<Argument>, to: Address) {
    let recipient = builder.input(Serialized(&to));

    builder.transfer_objects(args, recipient);
}

fn get_coins_from_tx(effects: TransactionEffects) -> Vec<Address> {
    match effects {
        TransactionEffects::V1(effects) => get_new_coins_from_created(effects.created),
        TransactionEffects::V2(effects) => get_new_coins_from_changes(effects.changed_objects),
    }
}

fn get_new_coins_from_created(created: Vec<ObjectReferenceWithOwner>) -> Vec<Address> {
    created
        .into_iter()
        .map(|new| new.reference.into_parts().0)
        .collect()
}

fn get_new_coins_from_changes(changed: Vec<ChangedObject>) -> Vec<Address> {
    changed
        .into_iter()
        .filter(|changed| changed.id_operation == IdOperation::Created)
        .map(|new| new.object_id)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use gas_provider_core::ProviderCore;
    use sui_crypto::secp256k1::Secp256k1PrivateKey;
    use sui_graphql_client::{
        Client,
        faucet::{FaucetClient, RequestStatus},
    };
    use sui_sdk_types::Address;
    use tokio::time::sleep;

    use crate::tx_helpers::create_coins_with_balance;

    async fn prepare_account(request_count: usize) -> (Address, Secp256k1PrivateKey) {
        let pk = Secp256k1PrivateKey::generate(rand::thread_rng());
        let address = pk.public_key().derive_address();
        let faucet = FaucetClient::local();

        for _ in 0..request_count {
            if let RequestStatus::Failure(err) = faucet.request(address).await.unwrap().status {
                panic!("{err}");
            }
            sleep(Duration::from_millis(550)).await;
        }

        (address, pk)
    }

    #[tokio::test]
    async fn test_xxx() {
        let (owner, pk) = prepare_account(3).await;

        let client = Arc::new(Client::new_localhost());

        let p = create_coins_with_balance(
            &client.clone(),
            &ProviderCore::new(client),
            100,
            10,
            owner,
            &pk,
            None,
        )
        .await;

        eprintln!("{p:#?}");
    }
}
