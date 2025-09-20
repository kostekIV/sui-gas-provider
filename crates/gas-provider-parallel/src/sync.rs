use std::{collections::HashSet, sync::Arc};

use deadpool::unmanaged::Pool;
use gas_provider_common::{ProviderError, ProviderResult};
use gas_provider_core::ProviderCore;
use parking_lot::Mutex;
use sui_crypto::SuiSigner;
use sui_graphql_client::Client;
use sui_sdk_types::{Address, ExecutionStatus};
use sui_transaction_builder::{TransactionBuilder, unresolved::Input};

use crate::{
    Coin, Config,
    client::ParallelClient,
    tx_helpers::{create_coins_with_balance, wait_for_tx},
};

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

        let coins = coin_addresses
            .into_iter()
            .map(|coin| Coin {
                address: coin,
                balance: config.initial_balance_per_coin,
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

        let coin_input: Input = (&coin_object).into();

        let reference_gas_price = self
            .client
            .reference_gas_price(None)
            .await?
            .ok_or(ProviderError::ReferenceGasPriceUnavailable)?;

        builder.add_gas_objects(vec![coin_input.with_owned_kind()]);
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

        let effects = match result {
            Ok(effects) => {
                if effects.status() == &ExecutionStatus::Success {
                    wait_for_tx(&self.client, effects.digest()).await;
                } else {
                    panic!("{effects:?}")
                }
                effects
            },
            Err(e) => return Err(e),
        };

        self.release_coin(coin_address).await;

        Ok(effects)
    }
}

#[cfg(test)]
mod tests {
    use std::{env, str::FromStr, sync::Arc, time::Duration};

    use sui_crypto::{SuiSigner, secp256k1::Secp256k1PrivateKey};
    use sui_graphql_client::{
        Client,
        faucet::{FaucetClient, RequestStatus},
    };
    use sui_sdk_types::{Address, Identifier};
    use sui_transaction_builder::{Function, TransactionBuilder};
    use tokio::time::sleep;

    use crate::{Config, ParallelClient, SyncClient};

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

    async fn test_concurrent_object_creation<S>(client: &SyncClient<S>)
    where
        S: SuiSigner + Clone + Sync + Send,
    {
        let futures: Vec<_> = (0..100)
            .map(|_| {
                let builder = create_simple_object_tx();
                client.fill_gas_and_execute(builder)
            })
            .collect();

        let results = futures::future::join_all(futures).await;

        // Check all succeeded
        for (i, result) in results.into_iter().enumerate() {
            match result {
                Ok(effects) => println!("Transaction {} succeeded: {:?}", i, effects.status()),
                Err(e) => println!("Transaction {} failed: {}", i, e),
            }
        }
    }

    #[tokio::test]
    async fn test_sync_client() {
        let (owner, pk) = prepare_account(10).await;
        let client = Arc::new(Client::new_localhost());
        let config = Config {
            max_concurrent_txs: 5,
            gas_budget: 1_000_000_000,
            initial_balance_per_coin: 1_000_000_000 * 2,
            max_gas_price: 200,
        };

        let sync_client = SyncClient::new(client, config, pk, owner).await.unwrap();

        test_concurrent_object_creation(&sync_client).await;
    }
}
