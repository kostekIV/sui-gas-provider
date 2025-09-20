use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use deadpool::unmanaged::Pool;
use gas_provider_common::{ProviderError, ProviderResult};
use gas_provider_core::ProviderCore;
use log::{debug, error, info, trace, warn};
use parking_lot::Mutex;
use sui_crypto::SuiSigner;
use sui_graphql_client::Client;
use sui_sdk_types::{Address, ExecutionStatus, Transaction, TransactionEffects};
use sui_transaction_builder::{TransactionBuilder, unresolved::Input};

use crate::{
    Coin, Config,
    client::{ClientError, ParallelClient},
    tx_helpers::{create_coins_with_balance, get_gas_object_from_effects, wait_for_tx},
};

const LOG_TARGET: &str = "gas_provider::sync";

#[derive(Clone)]
pub struct SyncClient<S> {
    client: Arc<Client>,
    provider_core: ProviderCore,
    config: Config,
    signer: S,
    owner: Address,
    coin_pool: Pool<Coin>,
    known_coin_addresses: Arc<Mutex<HashSet<Address>>>,
    is_failed: Arc<AtomicBool>,
}

impl<S: SuiSigner> SyncClient<S> {
    pub async fn new(
        client: Arc<Client>,
        config: Config,
        signer: S,
        owner: Address,
    ) -> ProviderResult<Self> {
        info!(
            target: LOG_TARGET,
            "Initializing SyncClient for owner: {owner}, pool_size: {}",
            config.max_concurrent_txs
        );

        let provider_core = ProviderCore::new(client.clone());

        let initial_coins =
            Self::create_initial_coins(&client, &provider_core, &config, &signer, owner).await?;

        let known_addresses = initial_coins
            .iter()
            .map(|c| *c.reference.object_id())
            .collect();

        info!(
            target: LOG_TARGET,
            "Created {} initial coins with balance {} each",
            initial_coins.len(),
            config.initial_balance_per_coin
        );

        Ok(Self {
            client,
            provider_core,
            config,
            signer,
            owner,
            coin_pool: Pool::from(initial_coins),
            known_coin_addresses: Arc::new(Mutex::new(known_addresses)),
            is_failed: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn create_initial_coins(
        client: &Arc<Client>,
        provider_core: &ProviderCore,
        config: &Config,
        signer: &S,
        owner: Address,
    ) -> ProviderResult<Vec<Coin>> {
        create_coins_with_balance(
            client,
            provider_core,
            config.initial_balance_per_coin,
            config.max_concurrent_txs,
            owner,
            signer,
            None,
        )
        .await
    }

    async fn acquire_coin(&self) -> ProviderResult<Coin> {
        trace!(
            target: LOG_TARGET,
            "Pool status before acquire: {} coins available",
            self.coin_pool.status().size
        );

        self.coin_pool
            .remove()
            .await
            .inspect(|coin| {
                debug!(
                    target: LOG_TARGET,
                    "Acquired coin: {} (balance: {})",
                    coin.reference.object_id(),
                    coin.balance
                );
            })
            .map_err(|e| {
                error!(
                    target: LOG_TARGET,
                    "Failed to acquire coin from pool: {e:?}"
                );
                ProviderError::NoCoinsAvailable
            })
    }

    async fn should_replenish_coin(&self, coin_balance: u64) -> bool {
        coin_balance < self.config.gas_budget
    }

    async fn replenish_coin(&self, depleted_coin_id: Address) -> ProviderResult<Coin> {
        info!(
            target: LOG_TARGET,
            "Replenishing depleted coin: {depleted_coin_id}"
        );

        let exclude_addresses: Vec<Address> = {
            let known = self.known_coin_addresses.lock();
            known
                .iter()
                .copied()
                .filter(|&addr| addr != depleted_coin_id)
                .collect()
        };

        let new_coin_addresses = create_coins_with_balance(
            &self.client,
            &self.provider_core,
            self.config.initial_balance_per_coin,
            1,
            self.owner,
            &self.signer,
            Some(exclude_addresses),
        )
        .await?;

        if new_coin_addresses.len() != 1 {
            error!(
                target: LOG_TARGET,
                "Expected 1 coin from replenishment, got {}",
                new_coin_addresses.len()
            );

            return Err(ProviderError::NoCoinsAvailable);
        }

        let new_coin = new_coin_addresses[0].clone();

        info!(
            target: LOG_TARGET,
            "Created replacement coin: {} with balance: {}",
            new_coin.reference.object_id(),
            new_coin.balance
        );

        let mut coin_addresses = self.known_coin_addresses.lock();
        coin_addresses.insert(*new_coin.reference.object_id());
        coin_addresses.remove(&depleted_coin_id);

        Ok(new_coin)
    }

    async fn return_coin(&self, coin: Coin) -> ProviderResult<()> {
        let current_balance = coin.balance;

        let coin = if self.should_replenish_coin(current_balance).await {
            let address = *coin.reference.object_id();
            debug!(
                target: LOG_TARGET,
                "Coin {address} needs replenishment (balance: {current_balance})"
            );
            self.replenish_coin(address).await?
        } else {
            coin
        };

        self.coin_pool.try_add(coin).unwrap();
        trace!(
            target: LOG_TARGET,
            "Pool after return: {} coins",
            self.coin_pool.status().size
        );

        Ok(())
    }

    async fn release_coin(&self, coin: Coin) -> bool {
        let id = *coin.reference.object_id();
        match self.return_coin(coin).await {
            Err(ProviderError::NoCoinsAvailable) => return false,
            Err(e) => error!(
                target: LOG_TARGET,
                "Failed to return coin {id}: {e}",

            ),
            Ok(_) => {},
        };

        true
    }

    async fn fill_gas_and_execute_internal(
        &self,
        mut builder: TransactionBuilder,
        gas_coin: Coin,
    ) -> ProviderResult<(TransactionEffects, Transaction)> {
        let coin_input = Input::by_id(*gas_coin.reference.object_id())
            .with_digest(*gas_coin.reference.digest())
            .with_version(gas_coin.reference.version());

        let reference_gas_price = self
            .client
            .reference_gas_price(None)
            .await
            .inspect_err(|e| error!(target: LOG_TARGET, "x {e:?}"))?
            .ok_or(ProviderError::ReferenceGasPriceUnavailable)?;

        let actual_gas_price = reference_gas_price.min(self.config.max_gas_price);

        trace!(
            target: LOG_TARGET,
            "Gas price: reference={reference_gas_price}, max={}, using={actual_gas_price}",
            self.config.max_gas_price
        );

        builder.add_gas_objects(vec![coin_input.with_owned_kind()]);
        builder.set_sender(self.owner);
        builder.set_gas_budget(self.config.gas_budget);
        builder.set_gas_price(actual_gas_price);

        let tx = builder.finish().map_err(|e| {
            error!(target: LOG_TARGET, "Failed to build transaction: {e}");
            ProviderError::TransactionBuildError(e.to_string())
        })?;

        let signature = self.signer.sign_transaction(&tx).map_err(|e| {
            error!(target: LOG_TARGET, "Failed to sign transaction: {e}");
            ProviderError::TransactionSigningError(e.to_string())
        })?;

        let effects = self
            .client
            .execute_tx(vec![signature], &tx)
            .await
            .inspect_err(|e| error!(target: LOG_TARGET, "x {e:?}"))?
            .ok_or(ProviderError::TransactionExecutionFailed)?;

        debug!(
            target: LOG_TARGET,
            "Transaction executed: digest={}, status={:?}",
            effects.digest(),
            effects.status()
        );

        Ok((effects, tx))
    }
}

impl<S: SuiSigner + Clone + Sync + Send> ParallelClient for SyncClient<S> {
    async fn fill_gas_and_execute(
        &self,
        builder: TransactionBuilder,
    ) -> Result<TransactionEffects, ClientError> {
        if self.is_failed.load(Ordering::Acquire) {
            return Err(ClientError::Unrecoverable(
                "Client is in failed state due to previous unrecoverable error".to_string(),
            ));
        }

        let coin = self.acquire_coin().await?;
        let execution_result = self
            .fill_gas_and_execute_internal(builder, coin.clone())
            .await;

        let effects = match execution_result {
            Ok((effects, tx)) => {
                let tx_digest = tx.digest();

                match effects.status() {
                    ExecutionStatus::Success => {
                        trace!(target: LOG_TARGET, "Transaction succeeded: {}", tx_digest);
                    },
                    status => {
                        warn!(target: LOG_TARGET, "Transaction failed with status: {:?}", status);
                    },
                }

                let finality_result = wait_for_tx(&self.client, tx_digest).await;
                if let Err(e) = finality_result {
                    error!(target: LOG_TARGET, "Failed to wait for transaction finality: {}", e);

                    let recovered_coin = get_gas_object_from_effects(coin, &effects);
                    if !self.release_coin(recovered_coin).await {
                        self.is_failed.store(true, Ordering::Release);

                        return Err(ClientError::Unrecoverable(format!(
                            "Failed to return coin after finality error: {}",
                            e
                        )));
                    }

                    return Err(ClientError::from(e));
                }

                trace!(target: LOG_TARGET, "Transaction finalized: {}", tx_digest);
                effects
            },
            Err(e) => {
                error!(target: LOG_TARGET, "Transaction execution failed: {}", e);

                if let Err(replenish_err) = self.replenish_coin(*coin.reference.object_id()).await {
                    error!(target: LOG_TARGET, "Critical: Failed to replenish coin: {}", replenish_err);
                    self.is_failed.store(true, Ordering::Release);

                    return Err(ClientError::Unrecoverable(format!(
                        "Cannot recover from execution failure: replenishment failed with {}",
                        replenish_err
                    )));
                }

                return Err(ClientError::from(e));
            },
        };

        let recovered_coin = get_gas_object_from_effects(coin, &effects);
        if !self.release_coin(recovered_coin).await {
            self.is_failed.store(true, Ordering::Release);

            return Err(ClientError::Unrecoverable(
                "Failed to return coin after successful execution".to_string(),
            ));
        }

        Ok(effects)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        str::FromStr,
        sync::Arc,
        time::{Duration, Instant},
    };

    use log::info;
    use rand::Rng;
    use sui_crypto::{SuiSigner, secp256k1::Secp256k1PrivateKey};
    use sui_graphql_client::{
        Client,
        faucet::{FaucetClient, RequestStatus},
    };
    use sui_sdk_types::{Address, ExecutionStatus, Identifier};
    use sui_transaction_builder::{Function, TransactionBuilder};
    use tokio::time::sleep;

    use crate::{Config, ParallelClient, SyncClient};

    const LOG_TARGET: &str = "gas_provider::test";

    async fn prepare_account(request_count: usize) -> (Address, Secp256k1PrivateKey) {
        let pk = Secp256k1PrivateKey::generate(rand::thread_rng());
        let address = pk.public_key().derive_address();
        let faucet = FaucetClient::local();

        info!(
            target: LOG_TARGET,
            "Preparing account {address} with {request_count} faucet allocations"
        );

        for _ in 0..request_count {
            if let RequestStatus::Failure(err) = faucet.request(address).await.unwrap().status {
                panic!("{err}");
            }
            sleep(Duration::from_millis(550)).await;
        }

        (address, pk)
    }

    fn get_package_id() -> String {
        env::var("PACKAGE_ID").unwrap()
    }

    pub fn create_simple_object_tx() -> TransactionBuilder {
        let mut builder = TransactionBuilder::new();

        let package_id = Address::from_str(&get_package_id()).unwrap();

        builder.move_call(
            Function::new(
                package_id,
                Identifier::from_static("create_object"),
                Identifier::from_static("create_object"),
                vec![],
            ),
            vec![],
        );

        builder
    }

    fn create_failing_tx() -> TransactionBuilder {
        let mut builder = TransactionBuilder::new();

        let package_id = Address::from_str(&get_package_id()).unwrap();

        builder.move_call(
            Function::new(
                package_id,
                Identifier::from_static("create_object"),
                Identifier::from_static("create_object_fail"),
                vec![],
            ),
            vec![],
        );

        builder
    }

    async fn test_mixed_success_failure<S>(
        client: &SyncClient<S>,
        total_txs: usize,
        failure_rate: (u32, u32),
    ) where
        S: SuiSigner + Clone + Sync + Send,
    {
        let rate = (failure_rate.0 as f64 / failure_rate.1 as f64) * 100.;

        info!(
            target: LOG_TARGET,
            "Starting {} mixed transactions with {:.1}% failure rate",
            total_txs,
            rate
        );

        let overall_start = Instant::now();
        let mut rng = rand::thread_rng();

        let futures: Vec<_> = (0..total_txs)
            .map(|i| {
                let should_fail = rng.gen_ratio(failure_rate.0, failure_rate.1);
                let builder = if should_fail {
                    create_failing_tx()
                } else {
                    create_simple_object_tx()
                };

                let tx_start = Instant::now();
                let client = client.clone();

                async move {
                    let result = client.fill_gas_and_execute(builder).await;
                    let duration = tx_start.elapsed();
                    (i, result, duration, should_fail)
                }
            })
            .collect();

        let results = futures::future::join_all(futures).await;

        let mut expected_success = 0;
        let mut expected_failure = 0;
        let mut unexpected_success = 0;
        let mut unexpected_failure = 0;
        let mut total_success_duration = Duration::from_secs(0);
        let mut total_failure_duration = Duration::from_secs(0);

        for (tx_index, result, duration, should_fail) in results.into_iter() {
            match (result, should_fail) {
                (Ok(effects), false) if effects.status() == &ExecutionStatus::Success => {
                    expected_success += 1;
                    total_success_duration += duration;
                },
                (Ok(effects), true) if effects.status() == &ExecutionStatus::Success => {
                    unexpected_success += 1;
                    log::warn!(
                        target: LOG_TARGET,
                        "Transaction {} unexpectedly succeeded in {:.3}s",
                        tx_index,
                        duration.as_secs_f64()
                    );
                },
                (Err(_), true) | (Ok(_), true) => {
                    expected_failure += 1;
                    total_failure_duration += duration;
                },
                (Ok(_), false) | (Err(_), false) => {
                    unexpected_failure += 1;
                    log::error!(
                        target: LOG_TARGET,
                        "Transaction {} unexpectedly failed in {:.3}s",
                        tx_index,
                        duration.as_secs_f64()
                    );
                },
            }
        }

        let total_duration = overall_start.elapsed();
        let avg_success_duration = if expected_success > 0 {
            total_success_duration / expected_success as u32
        } else {
            Duration::from_secs(0)
        };
        let avg_failure_duration = if expected_failure > 0 {
            total_failure_duration / expected_failure as u32
        } else {
            Duration::from_secs(0)
        };

        info!(
            target: LOG_TARGET,
            "\n===== Mixed Test Summary =====\n\
            Total execution time: {:.3}s\n\
            Expected results:\n\
              - Success: {} (avg: {:.3}s)\n\
              - Failure: {} (avg: {:.3}s)\n\
            Unexpected results:\n\
              - Success: {}\n\
              - Failure: {}\n\
            Overall throughput: {:.2} tx/s\n\
            Pool resilience: {:.1}% recovery rate\n\
            ================================",
            total_duration.as_secs_f64(),
            expected_success,
            avg_success_duration.as_secs_f64(),
            expected_failure,
            avg_failure_duration.as_secs_f64(),
            unexpected_success,
            unexpected_failure,
            total_txs as f64 / total_duration.as_secs_f64(),
            (expected_success + expected_failure) as f64 / total_txs as f64 * 100.0
        );

        assert_eq!(
            unexpected_success, 0,
            "Failing transactions should always fail"
        );
        assert_eq!(
            unexpected_failure, 0,
            "Valid transactions should always succeed"
        );
    }

    #[tokio::test]
    async fn test_client_with_failures() {
        let _ = env_logger::builder().is_test(true).try_init();

        let (owner, pk) = prepare_account(2).await;
        let client = Arc::new(Client::new_localhost());
        let config = Config {
            max_concurrent_txs: 100,
            gas_budget: 10_000_000,
            initial_balance_per_coin: 1_000_000_000,
            max_gas_price: 1500,
        };

        let client = SyncClient::new(client, config, pk, owner).await.unwrap();

        test_mixed_success_failure(&client, 1_000, (2, 10)).await;
    }

    #[tokio::test]
    async fn test_client_often_replenish() {
        let _ = env_logger::builder().is_test(true).try_init();

        let (owner, pk) = prepare_account(2).await;
        let client = Arc::new(Client::new_localhost());
        let config = Config {
            max_concurrent_txs: 10,
            gas_budget: 1_000_000_000,
            initial_balance_per_coin: 1_000_000_010,
            max_gas_price: 1500,
        };

        let client = SyncClient::new(client, config, pk, owner).await.unwrap();

        test_mixed_success_failure(&client, 30, (2, 10)).await;
    }
}
