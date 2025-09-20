use std::{sync::Arc, time::Duration};

use gas_provider_common::{Balance, ProviderError, ProviderResult};
use gas_provider_core::ProviderCore;
use log::{debug, error, info, trace};
use sui_crypto::SuiSigner;
use sui_graphql_client::Client;
use sui_sdk_types::{
    Address, Argument, ChangedObject, Digest, ExecutionStatus, IdOperation, ObjectIn, ObjectOut,
    ObjectReference, ObjectReferenceWithOwner, TransactionEffects, TransactionEffectsV1,
    TransactionEffectsV2,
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

    let total_budget =
        (base_cost + split_cost + transfer_cost) * 1_000 * (safety_overhead_percentage + 100) / 100;

    trace!(
        target: LOG_TARGET,
        "Budget calculation: {} coins = {} MIST",
        coins_created,
        total_budget
    );

    total_budget
}

pub async fn wait_for_tx(client: &Client, digest: Digest) -> ProviderResult<()> {
    let mut poll_count = 0;

    while client.transaction(digest).await?.is_none() {
        poll_count += 1;
        sleep(Duration::from_millis(100)).await;
    }

    debug!(
        target: LOG_TARGET,
        "Transaction {} finalized after {} polls",
        digest,
        poll_count
    );

    Ok(())
}

pub fn get_gas_object_from_effects(gas: Coin, effects: &TransactionEffects) -> Coin {
    let reference = match effects {
        TransactionEffects::V1(effects) => get_gas_object_from_v1(effects),
        TransactionEffects::V2(effects) => get_gas_object_from_v2(effects),
    };

    Coin {
        balance: (gas.balance as i128 - effects.gas_summary().net_gas_usage() as i128) as u64,
        reference: reference.reference,
    }
}

pub fn get_gas_object_from_v2(effects: &TransactionEffectsV2) -> ObjectReferenceWithOwner {
    let gas = &effects.changed_objects[effects.gas_object_index.unwrap() as usize];

    get_object_from_change(gas)
}

pub fn get_object_from_change(change: &ChangedObject) -> ObjectReferenceWithOwner {
    let (digest, owner) = match change.output_state {
        ObjectOut::ObjectWrite { digest, owner } => (digest, owner),
        _ => panic!("Unexpected object output state"),
    };

    let version = match change.input_state {
        ObjectIn::Exist { version, .. } => version,
        _ => 0,
    };

    ObjectReferenceWithOwner {
        reference: ObjectReference::new(change.object_id, version + 1, digest),
        owner,
    }
}

pub fn get_gas_object_from_v1(effects: &TransactionEffectsV1) -> ObjectReferenceWithOwner {
    effects.gas_object.clone()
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
        coin_count,
        balance,
        coin_owner
    );

    let budget = budget_for_create_coins_with_balance(coin_count as u64 + 1);
    let total_needed = (coin_count as u64 * balance) + budget;

    let coins = provider
        .get_gas_payment_for(coin_owner, total_needed, exclude)
        .await?;

    debug!(
        target: LOG_TARGET,
        "Using {} source coins for gas payment",
        coins.len()
    );

    let mut builder = TransactionBuilder::new();
    let mut gas_objects = vec![];

    for coin_id in &coins {
        let coin_object =
            client
                .object(*coin_id, None)
                .await?
                .ok_or(ProviderError::ObjectNotFound {
                    object_id: *coin_id,
                })?;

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
        Argument::Result(_) => {
            let coins_args: Vec<_> = (0..coin_count)
                .map(|i| split_result.nested(i as u16).unwrap())
                .collect();
            coins_args
        },
        _ => {
            return Err(ProviderError::TransactionBuildError(
                "Split did not return result".to_string(),
            ));
        },
    };

    transfer(&mut builder, new_coins, coin_owner);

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

    debug!(
        target: LOG_TARGET,
        "Transaction {}: {:?}",
        effects.digest(),
        effects.status()
    );

    if effects.status() != &ExecutionStatus::Success {
        error!(
            target: LOG_TARGET,
            "Transaction failed with status: {:?}",
            effects.status()
        );

        return Err(ProviderError::TransactionExecutionFailed);
    }

    wait_for_tx(client, transaction.digest()).await?;

    let mut coins = get_coins_from_tx(effects);

    if coins.len() != coin_count {
        error!(
            target: LOG_TARGET,
            "Coin count mismatch: expected {}, got {}",
            coin_count,
            coins.len()
        );

        return Err(ProviderError::Custom(format!(
            "expected to create {coin_count} coins, created {}",
            coins.len()
        )));
    }

    for coin in coins.iter_mut() {
        let obj = client
            .object(*coin.reference.object_id(), None)
            .await?
            .ok_or(ProviderError::ObjectNotFound {
                object_id: *coin.reference.object_id(),
            })?;

        *coin = ObjectReferenceWithOwner {
            reference: ObjectReference::new(obj.object_id(), obj.version(), obj.digest()),
            owner: coin.owner,
        }
    }

    let coins = coins
        .into_iter()
        .map(|c| Coin {
            reference: c.reference,
            balance,
        })
        .collect();

    info!(
        target: LOG_TARGET,
        "Successfully created {} coins",
        coin_count
    );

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

fn get_coins_from_tx(effects: TransactionEffects) -> Vec<ObjectReferenceWithOwner> {
    match effects {
        TransactionEffects::V1(effects) => effects.created,
        TransactionEffects::V2(effects) => get_new_coins_from_changes(effects.changed_objects),
    }
}

fn get_new_coins_from_changes(changed: Vec<ChangedObject>) -> Vec<ObjectReferenceWithOwner> {
    changed
        .into_iter()
        .filter_map(|changed| {
            if changed.id_operation == IdOperation::Created {
                Some(get_object_from_change(&changed))
            } else {
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use gas_provider_core::ProviderCore;
    use log::info;
    use sui_crypto::secp256k1::Secp256k1PrivateKey;
    use sui_graphql_client::{
        Client,
        faucet::{FaucetClient, RequestStatus},
    };
    use sui_sdk_types::Address;
    use tokio::time::sleep;

    use crate::tx_helpers::create_coins_with_balance;

    const LOG_TARGET: &str = "gas_provider::test";

    async fn prepare_account(request_count: usize) -> (Address, Secp256k1PrivateKey) {
        let pk = Secp256k1PrivateKey::generate(rand::thread_rng());
        let address = pk.public_key().derive_address();
        let faucet = FaucetClient::local();

        info!(
            target: LOG_TARGET,
            "Preparing account {} with {} faucet allocations",
            address,
            request_count
        );

        for _ in 0..request_count {
            let request_result = faucet.request(address).await.unwrap();
            if let RequestStatus::Failure(err) = request_result.status {
                panic!("Faucet request failed: {err}");
            }
            sleep(Duration::from_millis(550)).await;
        }

        (address, pk)
    }

    #[tokio::test]
    async fn test_create_coins() {
        let _ = env_logger::builder().is_test(true).try_init();

        let (owner, pk) = prepare_account(3).await;
        let client = Arc::new(Client::new_localhost());

        let created_coins = create_coins_with_balance(
            &client,
            &ProviderCore::new(client.clone()),
            100,
            10,
            owner,
            &pk,
            None,
        )
        .await;

        match created_coins {
            Ok(coins) => {
                info!(target: LOG_TARGET, "Successfully created {} coins", coins.len());
                assert_eq!(coins.len(), 10);
            },
            Err(e) => panic!("Failed to create coins: {}", e),
        }
    }
}
