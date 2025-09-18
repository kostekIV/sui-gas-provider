use std::{collections::HashSet, sync::Arc};

use deadpool::unmanaged::Pool;
use futures::future::join_all;
use gas_provider_common::{ProviderError, ProviderResult};
use gas_provider_core::ProviderCore;
use parking_lot::Mutex;
use sui_crypto::SuiSigner;
use sui_graphql_client::Client;
use sui_sdk_types::Address;
use sui_transaction_builder::TransactionBuilder;

use crate::{Coin, Config, client::ParallelClient, tx_helpers::create_coins_with_balance};

#[derive(Clone)]
pub struct SyncClient<S> {
    client: Arc<Client>,
    provider_core: ProviderCore,
    config: Config,
    signer: S,
    owner: Address,
    coin_pool: Pool<Coin>,
    known_coin_addresses: Arc<Mutex<HashSet<Address>>>,
}

impl<S: SuiSigner> SyncClient<S> {
    pub async fn new(
        client: Arc<Client>,
        config: Config,
        signer: S,
        owner: Address,
    ) -> ProviderResult<Self> {
        let provider_core = ProviderCore::new(client.clone());

        let initial_coins =
            Self::create_initial_coins(&client, &provider_core, &config, &signer, owner).await?;

        let known_addresses = initial_coins.iter().map(|c| c.address).collect();

        Ok(Self {
            client,
            provider_core,
            config,
            signer,
            owner,
            coin_pool: Pool::from(initial_coins),
            known_coin_addresses: Arc::new(Mutex::new(known_addresses)),
        })
    }

    async fn create_initial_coins(
        client: &Arc<Client>,
        provider_core: &ProviderCore,
        config: &Config,
        signer: &S,
        owner: Address,
    ) -> ProviderResult<Vec<Coin>> {
        let coin_addresses = create_coins_with_balance(
            client,
            provider_core,
            config.initial_balance_per_coin,
            config.max_concurrent_txs,
            owner,
            signer,
            None,
        )
        .await?;

        let coin_futures: Vec<_> = coin_addresses
            .into_iter()
            .map(|address| provider_core.get_coin(address))
            .collect();

        let coin_objects = join_all(coin_futures)
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;

        let coins = coin_objects
            .into_iter()
            .map(|coin| Coin {
                address: *coin.id(),
                balance: coin.balance(),
            })
            .collect();

        Ok(coins)
    }

    async fn acquire_coin(&self) -> ProviderResult<Address> {
        self.coin_pool
            .remove()
            .await
            .map(|coin| coin.address)
            .map_err(|_| ProviderError::NoCoinsAvailable)
    }

    async fn should_replenish_coin(&self, coin_balance: u64) -> bool {
        coin_balance < self.config.gas_budget
    }

    async fn replenish_coin(&self, depleted_coin_id: Address) -> ProviderResult<Coin> {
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
            return Err(ProviderError::NoCoinsAvailable);
        }

        let new_coin = self.provider_core.get_coin(new_coin_addresses[0]).await?;

        let mut coin_addresses = self.known_coin_addresses.lock();
        coin_addresses.insert(*new_coin.id());
        coin_addresses.remove(&depleted_coin_id);

        Ok(Coin {
            address: *new_coin.id(),
            balance: new_coin.balance(),
        })
    }

    async fn return_coin(&self, coin_address: Address) -> ProviderResult<()> {
        let coin_object = self.provider_core.get_coin(coin_address).await?;

        let coin = if self.should_replenish_coin(coin_object.balance()).await {
            self.replenish_coin(coin_address).await?
        } else {
            Coin {
                address: *coin_object.id(),
                balance: coin_object.balance(),
            }
        };

        self.coin_pool.try_add(coin).unwrap();

        Ok(())
    }

    async fn release_coin(&self, coin_address: Address) {
        if let Err(e) = self.return_coin(coin_address).await {
            eprintln!("Failed to return coin {coin_address}: {e}");
        }
    }

    async fn fill_gas_and_execute_internal(
        &self,
        mut builder: TransactionBuilder,
        gas_coin: Address,
    ) -> ProviderResult<sui_sdk_types::TransactionEffects> {
        let coin_object =
            self.client
                .object(gas_coin, None)
                .await?
                .ok_or(ProviderError::ObjectNotFound {
                    object_id: gas_coin,
                })?;

        let reference_gas_price = self
            .client
            .reference_gas_price(None)
            .await?
            .ok_or(ProviderError::ReferenceGasPriceUnavailable)?;

        builder.add_gas_objects(vec![&coin_object]);
        builder.set_sender(self.owner);
        builder.set_gas_budget(self.config.gas_budget);
        builder.set_gas_price(reference_gas_price.max(self.config.max_gas_price));

        let tx = builder
            .finish()
            .map_err(|e| ProviderError::TransactionBuildError(e.to_string()))?;

        let signature = self
            .signer
            .sign_transaction(&tx)
            .map_err(|e| ProviderError::TransactionSigningError(e.to_string()))?;

        let effects = self.client.execute_tx(vec![signature], &tx).await;

        effects?.ok_or(ProviderError::TransactionExecutionFailed)
    }
}

impl<S: SuiSigner + Clone + Sync + Send> ParallelClient for SyncClient<S> {
    async fn fill_gas_and_execute(
        &self,
        builder: TransactionBuilder,
    ) -> ProviderResult<sui_sdk_types::TransactionEffects> {
        let coin_address = self.acquire_coin().await?;

        let result = self
            .fill_gas_and_execute_internal(builder, coin_address)
            .await;

        self.release_coin(coin_address).await;

        result
    }
}
