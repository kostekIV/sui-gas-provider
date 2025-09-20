use std::{sync::Arc, time::Duration};

use gas_provider_common::{Balance, ProviderError, ProviderResult};
use gas_provider_core::ProviderCore;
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

fn budget_for_create_coins_with_balance(coins_created: u64) -> u64 {
    let base_cost = 1_000;
    let safety_overhead_percentage = 5;

    let split_cost = 2_000 + (coins_created * 10_000);
    let transfer_cost = coins_created * 1_000;

    let total_budget =
        (base_cost + split_cost + transfer_cost) * 1_000 * (safety_overhead_percentage + 100) / 100;

    eprintln!(
        "[budget_for_create_coins_with_balance] Calculating for {} coins",
        coins_created
    );
    eprintln!("  - base_cost: {}", base_cost * 1_000);
    eprintln!("  - split_cost: {}", split_cost * 1_000);
    eprintln!("  - transfer_cost: {}", transfer_cost * 1_000);
    eprintln!("  - safety_overhead: {}%", safety_overhead_percentage);
    eprintln!("  - total_budget: {}", total_budget);

    total_budget
}

pub async fn wait_for_tx(client: &Client, digest: Digest) -> ProviderResult<()> {
    eprintln!("[wait_for_tx] Waiting for transaction finality: {}", digest);

    let mut poll_count = 0;
    while client.transaction(digest).await?.is_none() {
        poll_count += 1;
        if poll_count % 10 == 0 {
            eprintln!("[wait_for_tx] Still waiting for {digest}, polls: {poll_count}");
        }
        sleep(Duration::from_millis(100)).await;
    }

    eprintln!(
        "[wait_for_tx] Transaction finalized after {} polls: {}",
        poll_count, digest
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
        _ => panic!(""),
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
    eprintln!("[create_coins_with_balance] Starting coin creation");
    eprintln!("  - owner: {}", coin_owner);
    eprintln!("  - coin_count: {}", coin_count);
    eprintln!("  - balance_per_coin: {}", balance);
    eprintln!("  - total_value_needed: {}", coin_count as u64 * balance);

    if let Some(ref excluded) = exclude {
        eprintln!("  - excluding {} addresses", excluded.len());
        for addr in excluded {
            eprintln!("    - {}", addr);
        }
    }

    let budget = budget_for_create_coins_with_balance(coin_count as u64 + 1);
    let total_needed = (coin_count as u64 * balance) + budget;

    eprintln!(
        "[create_coins_with_balance] Total funds needed: {} (value: {} + budget: {})",
        total_needed,
        coin_count as u64 * balance,
        budget
    );

    let coins = provider
        .get_gas_payment_for(coin_owner, total_needed, exclude)
        .await
        .map_err(|e| {
            eprintln!(
                "[create_coins_with_balance] ERROR: Failed to get gas payment coins: {}",
                e
            );
            e
        })?;

    eprintln!(
        "[create_coins_with_balance] Got {} source coins for gas payment:",
        coins.len()
    );
    for coin_id in &coins {
        eprintln!("  - {}", coin_id);
    }

    let mut builder = TransactionBuilder::new();
    let mut gas_objects = vec![];

    for (index, coin_id) in coins.iter().enumerate() {
        eprintln!(
            "[create_coins_with_balance] Fetching coin object {}/{}: {}",
            index + 1,
            coins.len(),
            coin_id
        );

        let coin_object = client
            .object(*coin_id, None)
            .await
            .map_err(|e| {
                eprintln!(
                    "[create_coins_with_balance] ERROR: Failed to fetch coin object {}: {}",
                    coin_id, e
                );
                e
            })?
            .ok_or_else(|| {
                eprintln!(
                    "[create_coins_with_balance] ERROR: Coin object not found: {}",
                    coin_id
                );
                ProviderError::ObjectNotFound {
                    object_id: *coin_id,
                }
            })?;

        eprintln!(
            "  - Retrieved coin {} with version {:?}",
            coin_id,
            coin_object.version()
        );

        let coin_input: Input = (&coin_object).into();
        gas_objects.push(coin_input.with_owned_kind());
    }

    eprintln!("[create_coins_with_balance] Fetching reference gas price");
    let reference_gas_price = client
        .reference_gas_price(None)
        .await
        .map_err(|e| {
            eprintln!(
                "[create_coins_with_balance] ERROR: Failed to get reference gas price: {}",
                e
            );
            e
        })?
        .ok_or_else(|| {
            eprintln!("[create_coins_with_balance] ERROR: Reference gas price unavailable");
            ProviderError::ReferenceGasPriceUnavailable
        })?;

    eprintln!(
        "[create_coins_with_balance] Reference gas price: {}",
        reference_gas_price
    );

    builder.add_gas_objects(gas_objects);
    builder.set_gas_price(reference_gas_price);

    let gas_coin = builder.gas();
    eprintln!(
        "[create_coins_with_balance] Splitting gas coin into {} coins with balance {} each",
        coin_count, balance
    );

    let split_result = split(&mut builder, gas_coin, balance, coin_count);

    let new_coins = match split_result {
        Argument::Result(_) => {
            let coins_args: Vec<_> = (0..coin_count)
                .map(|i| split_result.nested(i as u16).unwrap())
                .collect();
            eprintln!(
                "[create_coins_with_balance] Created {} coin arguments from split",
                coins_args.len()
            );
            coins_args
        },
        _ => {
            eprintln!(
                "[create_coins_with_balance] ERROR: Split did not return expected Result argument"
            );

            return Err(ProviderError::TransactionBuildError(
                "Split did not return result".to_string(),
            ));
        },
    };

    eprintln!(
        "[create_coins_with_balance] Transferring {} new coins to {}",
        new_coins.len(),
        coin_owner
    );
    transfer(&mut builder, new_coins, coin_owner);

    builder.set_gas_budget(budget);
    builder.set_sender(coin_owner);

    eprintln!("[create_coins_with_balance] Building transaction with:");
    eprintln!("  - sender: {}", coin_owner);
    eprintln!("  - gas_budget: {}", budget);
    eprintln!("  - gas_price: {}", reference_gas_price);

    let transaction = builder.finish().map_err(|e| {
        eprintln!(
            "[create_coins_with_balance] ERROR: Failed to build transaction: {}",
            e
        );
        ProviderError::TransactionBuildError(e.to_string())
    })?;

    eprintln!("[create_coins_with_balance] Signing transaction");
    let signature = signer.sign_transaction(&transaction).map_err(|e| {
        eprintln!(
            "[create_coins_with_balance] ERROR: Failed to sign transaction: {}",
            e
        );
        ProviderError::TransactionSigningError(e.to_string())
    })?;

    eprintln!("[create_coins_with_balance] Executing transaction");
    let effects = client
        .execute_tx(vec![signature], &transaction)
        .await
        .map_err(|e| {
            eprintln!(
                "[create_coins_with_balance] ERROR: Transaction execution failed: {}",
                e
            );
            e
        })?
        .ok_or_else(|| {
            eprintln!("[create_coins_with_balance] ERROR: Transaction execution returned None");
            ProviderError::TransactionExecutionFailed
        })?;

    eprintln!(
        "[create_coins_with_balance] Transaction digest: {}",
        effects.digest()
    );
    eprintln!(
        "[create_coins_with_balance] Execution status: {:?}",
        effects.status()
    );
    eprintln!("[create_coins_with_balance] Effects: {:?}", effects);

    if effects.status() == &ExecutionStatus::Success {
        eprintln!("[create_coins_with_balance] Transaction successful, waiting for finality");
        wait_for_tx(&client, transaction.digest()).await?;
    } else {
        eprintln!(
            "[create_coins_with_balance] PANIC: Transaction failed with status: {:?}",
            effects.status()
        );
        eprintln!("Effects details: {:#?}", effects);

        return Err(ProviderError::TransactionExecutionFailed);
    }

    let mut coins = get_coins_from_tx(effects);
    eprintln!(
        "[create_coins_with_balance] Extracted {} coin addresses from transaction",
        coins.len()
    );
    for (index, coin) in coins.iter().enumerate() {
        eprintln!("  - Coin {}: {}", index + 1, coin.reference.object_id());
    }

    if coins.len() != coin_count {
        eprintln!(
            "[create_coins_with_balance] ERROR: Coin count mismatch - expected {}, got {}",
            coin_count,
            coins.len()
        );

        return Err(ProviderError::Custom(format!(
            "expected to create {coin_count} coins, created {}",
            coins.len()
        )));
    }

    eprintln!(
        "[create_coins_with_balance] Successfully created {} coins",
        coins.len()
    );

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

    Ok(coins)
}

fn split(
    builder: &mut TransactionBuilder,
    coin: Argument,
    balance: Balance,
    coin_count: usize,
) -> Argument {
    eprintln!(
        "[split] Creating split transaction for {} coins with balance {} each",
        coin_count, balance
    );

    let amounts: Vec<_> = (0..coin_count)
        .map(|i| {
            let amount_arg = builder.input(Serialized(&balance));
            eprintln!("[split] Amount argument {}: {:?}", i, amount_arg);
            amount_arg
        })
        .collect();

    let split_result = builder.split_coins(coin, amounts);
    eprintln!("[split] Split result: {:?}", split_result);

    split_result
}

fn transfer(builder: &mut TransactionBuilder, args: Vec<Argument>, to: Address) {
    eprintln!("[transfer] Transferring {} objects to {}", args.len(), to);

    let recipient = builder.input(Serialized(&to));
    eprintln!("[transfer] Recipient argument: {:?}", recipient);

    builder.transfer_objects(args, recipient);
    eprintln!("[transfer] Transfer command added to builder");
}

fn get_coins_from_tx(effects: TransactionEffects) -> Vec<ObjectReferenceWithOwner> {
    eprintln!("[get_coins_from_tx] Extracting coin addresses from transaction effects");

    let coins = match effects {
        TransactionEffects::V1(effects) => {
            eprintln!(
                "[get_coins_from_tx] Processing V1 effects with {} created objects",
                effects.created.len()
            );
            effects.created
        },
        TransactionEffects::V2(effects) => {
            eprintln!(
                "[get_coins_from_tx] Processing V2 effects with {} changed objects",
                effects.changed_objects.len()
            );
            get_new_coins_from_changes(effects.changed_objects.clone())
        },
    };

    eprintln!(
        "[get_coins_from_tx] Extracted {} coin addresses",
        coins.len()
    );

    coins
}

fn get_new_coins_from_changes(changed: Vec<ChangedObject>) -> Vec<ObjectReferenceWithOwner> {
    eprintln!(
        "[get_new_coins_from_changes] Processing {} changed objects",
        changed.len()
    );

    let coins: Vec<_> = changed
        .into_iter()
        .enumerate()
        .filter_map(|(index, changed)| {
            eprintln!(
                "[get_new_coins_from_changes] Object {}: {} - operation: {:?}",
                index, changed.object_id, changed.id_operation
            );

            if changed.id_operation == IdOperation::Created {
                Some(get_object_from_change(&changed))
            } else {
                eprintln!("  - Skipping non-created object");
                None
            }
        })
        .collect();

    eprintln!(
        "[get_new_coins_from_changes] Filtered to {} created coins",
        coins.len()
    );

    coins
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

        eprintln!("[prepare_account] Generated address: {}", address);
        eprintln!(
            "[prepare_account] Requesting {} faucet allocations",
            request_count
        );

        for i in 0..request_count {
            eprintln!(
                "[prepare_account] Faucet request {}/{}",
                i + 1,
                request_count
            );

            let request_result = faucet.request(address).await.unwrap();
            match request_result.status {
                RequestStatus::Success => {
                    eprintln!("[prepare_account] Faucet request {} successful", i + 1);
                },
                RequestStatus::Failure(ref err) => {
                    eprintln!("[prepare_account] ERROR: Faucet request failed: {}", err);
                    panic!("{err}");
                },
            }

            sleep(Duration::from_millis(550)).await;
        }

        eprintln!("[prepare_account] Account preparation complete");

        (address, pk)
    }

    #[tokio::test]
    async fn test_xxx() {
        eprintln!("[test_xxx] Starting test");

        let (owner, pk) = prepare_account(3).await;
        eprintln!("[test_xxx] Account prepared: {}", owner);

        let client = Arc::new(Client::new_localhost());
        eprintln!("[test_xxx] Client connected to localhost");

        eprintln!("[test_xxx] Creating 10 coins with balance 100 each");
        let created_coins = create_coins_with_balance(
            &client.clone(),
            &ProviderCore::new(client),
            100,
            10,
            owner,
            &pk,
            None,
        )
        .await;

        eprintln!("[test_xxx] Test result: {:#?}", created_coins);

        match created_coins {
            Ok(ref coins) => {
                eprintln!("[test_xxx] Successfully created {} coins", coins.len());
            },
            Err(ref e) => {
                eprintln!("[test_xxx] Failed to create coins: {}", e);
            },
        }

        eprintln!("[test_xxx] Test complete");
    }
}
