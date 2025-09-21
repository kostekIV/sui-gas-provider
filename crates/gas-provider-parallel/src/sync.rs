use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use deadpool::unmanaged::Pool;
use gas_provider_common::{ClientResult, ParallelClient, ProviderError, ProviderResult};
use gas_provider_core::ProviderCore;
use log::{debug, error, info, trace, warn};
use sui_crypto::SuiSigner;
use sui_graphql_client::Client;
use sui_sdk_types::{Address, ExecutionStatus, Transaction, TransactionEffects};
use sui_transaction_builder::{TransactionBuilder, unresolved::Input};
use tokio::sync::Mutex;

use crate::{
    Coin, Config,
    tx_helpers::{create_coins_with_balance, get_gas_object_from_effects, wait_for_tx},
};

const LOG_TARGET: &str = "gas_provider::sync";

/// Pool-based gas provider for concurrent transaction execution.
///
/// Maintains a fixed-size pool of gas coins that are acquired for transaction
/// execution and returned after use. Coins below the gas budget threshold are
/// automatically replaced. The client marks itself as failed if it cannot
/// maintain the pool due to insufficient funds.
#[derive(Clone)]
pub struct PoolClient<S> {
    client: Arc<Client>,
    provider_core: ProviderCore,
    config: Config,
    signer: S,
    owner: Address,
    coin_pool: Pool<Coin>,
    known_coin_addresses: Arc<Mutex<HashSet<Address>>>,
    is_failed: Arc<AtomicBool>,
}

impl<S: SuiSigner> PoolClient<S> {
    /// Creates a new gas provider with the specified configuration.
    ///
    /// Initializes a pool of gas coins based on `config.max_concurrent_txs`.
    /// Each coin is created with `config.initial_balance_per_coin` balance.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Initial coin creation fails
    /// - Owner account has insufficient funds
    /// - Network connectivity issues occur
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

        let initial_coins = create_coins_with_balance(
            &client,
            &provider_core,
            config.initial_balance_per_coin,
            config.max_concurrent_txs,
            owner,
            &signer,
            None,
        )
        .await?;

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
        // This function must be fully guarded by a lock.
        // TODO: Instead of using an async lock, use a task synchronized via channels.
        let mut known = self.known_coin_addresses.lock().await;

        let exclude_addresses: Vec<Address> = known
            .iter()
            .copied()
            .filter(|&addr| addr != depleted_coin_id)
            .collect();

        let new_coins = create_coins_with_balance(
            &self.client,
            &self.provider_core,
            self.config.initial_balance_per_coin,
            1,
            self.owner,
            &self.signer,
            Some(exclude_addresses),
        )
        .await?;

        if new_coins.len() != 1 {
            error!(
                target: LOG_TARGET,
                "Expected 1 coin from replenishment, got {}",
                new_coins.len()
            );

            return Err(ProviderError::NoCoinsAvailable);
        }

        let new_coin = new_coins[0].clone();

        info!(
            target: LOG_TARGET,
            "Created replacement coin: {} with balance: {}",
            new_coin.reference.object_id(),
            new_coin.balance
        );

        known.insert(*new_coin.reference.object_id());
        known.remove(&depleted_coin_id);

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
            .inspect_err(|e| error!(target: LOG_TARGET, "{e:?}"))?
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

impl<S: SuiSigner + Clone + Sync + Send> ParallelClient for PoolClient<S> {
    /// Executes a transaction using a coin from the pool.
    ///
    /// Acquires a gas coin, executes the transaction, and returns the coin
    /// to the pool (or creates a replacement if depleted). The client enters
    /// a failed state if it cannot replenish depleted coins.
    ///
    /// # Returns
    ///
    /// - `ClientResult::Ok` - Transaction executed successfully
    /// - `ClientResult::Recoverable` - Temporary failure, retry possible
    /// - `ClientResult::Unrecoverable` - Pool exhausted, client permanently
    ///   failed
    async fn fill_gas_and_execute(&self, builder: TransactionBuilder) -> ClientResult {
        if self.is_failed.load(Ordering::Acquire) {
            return ClientResult::Unrecoverable(ProviderError::Custom(
                "Client is in failed state due to previous unrecoverable error".to_string(),
            ));
        }

        let coin = match self.acquire_coin().await {
            Ok(coin) => coin,
            Err(e) => return ClientResult::Recoverable(e),
        };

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

                        return ClientResult::Unrecoverable(ProviderError::Custom(format!(
                            "Failed to return coin after finality error: {}",
                            e
                        )));
                    }

                    return ClientResult::Recoverable(e);
                }

                trace!(target: LOG_TARGET, "Transaction finalized: {}", tx_digest);
                effects
            },
            Err(e) => {
                error!(target: LOG_TARGET, "Transaction execution failed: {}", e);

                if let Err(replenish_err) = self.replenish_coin(*coin.reference.object_id()).await {
                    error!(target: LOG_TARGET, "Critical: Failed to replenish coin: {}", replenish_err);
                    self.is_failed.store(true, Ordering::Release);

                    return ClientResult::Unrecoverable(ProviderError::Custom(format!(
                        "Cannot recover from execution failure: replenishment failed with {}",
                        replenish_err
                    )));
                }

                return ClientResult::Recoverable(e);
            },
        };

        let recovered_coin = get_gas_object_from_effects(coin, &effects);
        if !self.release_coin(recovered_coin).await {
            self.is_failed.store(true, Ordering::Release);

            return ClientResult::Unrecoverable(ProviderError::Custom(
                "Failed to return coin after successful execution".to_string(),
            ));
        }

        ClientResult::Ok(effects)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use log::info;
    use sui_graphql_client::Client;
    use test_utils::{prepare_account, test_mixed_success_failure};

    use crate::{Config, PoolClient, sync::LOG_TARGET};

    #[tokio::test]
    async fn test_client_with_failures() {
        let _ = env_logger::builder().is_test(true).try_init();

        let (owner, pk) = prepare_account(2).await;
        let client = Arc::new(Client::new_localhost());
        let config = Config {
            max_concurrent_txs: 200,
            gas_budget: 10_000_000,
            initial_balance_per_coin: 1_000_000_000,
            max_gas_price: 1500,
        };

        let client = PoolClient::new(client, config, pk, owner).await.unwrap();

        let summary = test_mixed_success_failure(&client, 10_000, (2, 10)).await;

        info!(target: LOG_TARGET, "{summary}");

        let allowed_unexpected_tx = 0;

        assert!(
            summary.unexpected_success <= allowed_unexpected_tx,
            "Failing transactions should always fail"
        );
        assert!(
            summary.unexpected_failure <= allowed_unexpected_tx,
            "Valid transactions should always succeed"
        );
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

        let client = PoolClient::new(client, config, pk, owner).await.unwrap();

        let summary = test_mixed_success_failure(&client, 30, (2, 10)).await;

        info!(target: LOG_TARGET, "{summary}");

        let allowed_unexpected_tx = 0;

        assert!(
            summary.unexpected_success <= allowed_unexpected_tx,
            "Failing transactions should always fail"
        );
        assert!(
            summary.unexpected_failure <= allowed_unexpected_tx,
            "Valid transactions should always succeed"
        );
    }
}
