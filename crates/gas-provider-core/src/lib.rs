use std::{collections::BTreeSet, sync::Arc};

use gas_provider_common::{ProviderError, ProviderResult, SUI_COIN_TYPE};
use sui_graphql_client::{Client, Direction, Page, PaginationFilter, query_types::ObjectFilter};
use sui_sdk_types::{Address, framework::Coin};

#[derive(Clone)]
pub struct ProviderCore {
    client: Arc<Client>,
}

impl ProviderCore {
    pub fn new(client: Arc<Client>) -> Self {
        Self { client }
    }

    pub fn new_devnet() -> Self {
        Self {
            client: Arc::new(Client::new_devnet()),
        }
    }

    async fn get_coins(
        &self,
        owner: Address,
        cursor: Option<String>,
        excluded_coins: Option<&BTreeSet<Address>>,
    ) -> ProviderResult<Page<Coin<'static>>> {
        let coins = self
            .client
            .coins(
                owner,
                Some(SUI_COIN_TYPE),
                PaginationFilter {
                    direction: Default::default(),
                    cursor,
                    limit: None,
                },
            )
            .await?;

        let (info, data) = coins.into_parts();

        let filtered_data = if let Some(excluded_coins) = excluded_coins {
            data.into_iter()
                .filter(|coin| !excluded_coins.contains(coin.id()))
                .collect()
        } else {
            data
        };

        Ok(Page::new(info, filtered_data))
    }

    pub async fn get_gas_payment_for(
        &self,
        owner: Address,
        budget: u64,
        exclude: Option<Vec<Address>>,
    ) -> ProviderResult<Vec<Address>> {
        let excluded = exclude.map(BTreeSet::from_iter);

        let coins = self.get_coins(owner, None, excluded.as_ref()).await?;

        let mut total_balance = Self::balance_in_coins(coins.data());
        let mut page_info = coins.page_info().clone();
        let mut available_coins = coins.data().to_vec();

        while total_balance < budget && page_info.has_next_page && page_info.end_cursor.is_some() {
            let next_coins = self
                .get_coins(owner, page_info.end_cursor.to_owned(), excluded.as_ref())
                .await?;

            total_balance += Self::balance_in_coins(next_coins.data());
            page_info = next_coins.page_info().clone();
            available_coins.extend_from_slice(next_coins.data());
        }

        if total_balance < budget {
            return Err(ProviderError::InsufficientBalance {
                required: budget,
                available: total_balance,
            });
        }

        let selected_coins = Self::select_coins_for_budget(available_coins, budget);

        Ok(selected_coins.into_iter().map(|coin| *coin.id()).collect())
    }

    pub fn select_coins_for_budget(
        mut coins: Vec<Coin<'static>>,
        budget: u64,
    ) -> Vec<Coin<'static>> {
        coins.sort_unstable_by_key(|coin| -(coin.balance() as i128));

        let mut selected = Vec::new();
        let mut accumulated_balance = 0;

        for coin in coins {
            accumulated_balance += coin.balance();
            selected.push(coin);

            if accumulated_balance >= budget {
                break;
            }
        }

        selected
    }

    pub async fn get_coin(&self, address: Address) -> ProviderResult<Coin<'static>> {
        let object = self
            .client
            .object(address, None)
            .await?
            .ok_or(ProviderError::ObjectNotFound { object_id: address })?;

        Ok(Coin::try_from_object(&object)
            .ok_or(ProviderError::Custom("Object is not a coin".to_owned()))?
            .into_owned())
    }

    pub async fn get_coins_by_address(
        &self,
        object_ids: Vec<Address>,
    ) -> ProviderResult<Vec<Coin<'static>>> {
        let mut cursor = None;
        let mut coins = vec![];

        while cursor.is_none() {
            let resp = self
                .client
                .objects(
                    Some(ObjectFilter {
                        type_: None,
                        owner: None,
                        object_ids: Some(object_ids.clone()),
                    }),
                    PaginationFilter {
                        direction: Direction::Forward,
                        cursor,
                        limit: None,
                    },
                )
                .await?;

            let (page_info, fetched_coins) = resp.into_parts();

            if page_info.has_next_page {
                cursor = page_info.end_cursor
            } else {
                cursor = None
            }

            for c in fetched_coins {
                coins.push(
                    Coin::try_from_object(&c)
                        .ok_or(ProviderError::Custom("Object is not a coin".to_owned()))?
                        .into_owned(),
                )
            }
        }

        Ok(coins)
    }

    pub fn balance_in_coins(coins: &[Coin]) -> u64 {
        coins.iter().map(|coin| coin.balance()).sum()
    }

    pub async fn find_coins_with_sufficient_balance(
        &self,
        owner: Address,
        required_balance: u64,
        exclude: Option<Vec<Address>>,
    ) -> ProviderResult<Vec<Coin<'static>>> {
        let excluded = exclude.map(BTreeSet::from_iter);
        let mut all_coins = Vec::new();
        let mut cursor = None;
        let mut total_balance = 0;

        loop {
            let page = self.get_coins(owner, cursor, excluded.as_ref()).await?;
            let page_balance = Self::balance_in_coins(page.data());

            all_coins.extend_from_slice(page.data());
            total_balance += page_balance;

            if total_balance >= required_balance {
                break;
            }

            if !page.page_info().has_next_page || page.page_info().end_cursor.is_none() {
                return Err(ProviderError::InsufficientBalance {
                    required: required_balance,
                    available: total_balance,
                });
            }

            cursor = page.page_info().end_cursor.clone();
        }

        Ok(all_coins)
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use gas_provider_common::ProviderError;
    use sui_crypto::secp256k1::Secp256k1PrivateKey;
    use sui_graphql_client::{
        Client,
        faucet::{FaucetClient, RequestStatus},
    };
    use sui_sdk_types::{Address, Object, framework::Coin};
    use tokio::time::sleep;

    use crate::ProviderCore;

    const FAUCET_AIRDROP: u64 = 1000000000000;
    const SUI_COIN_TEMPLATE: &[u8] = &[
        0, 1, 1, 32, 79, 43, 0, 0, 0, 0, 0, 40, 35, 95, 175, 213, 151, 87, 206, 190, 35, 131, 79,
        35, 254, 22, 15, 181, 40, 108, 28, 77, 68, 229, 107, 254, 191, 160, 196, 186, 42, 2, 122,
        53, 52, 133, 199, 58, 0, 0, 0, 0, 0, 79, 255, 208, 0, 85, 34, 190, 75, 192, 41, 114, 76,
        127, 15, 110, 215, 9, 58, 107, 243, 160, 155, 144, 230, 47, 97, 220, 21, 24, 30, 26, 62,
        32, 17, 197, 192, 38, 64, 173, 142, 143, 49, 111, 15, 211, 92, 84, 48, 160, 243, 102, 229,
        253, 251, 137, 210, 101, 119, 173, 228, 51, 141, 20, 15, 85, 96, 19, 15, 0, 0, 0, 0, 0,
    ];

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

    // todo: run tests on localnet

    async fn get_first_coin_id(provider: &ProviderCore, address: Address) -> Address {
        let coins = provider.get_coins(address, None, None).await.unwrap();
        *coins.data()[0].id()
    }

    async fn get_balance(provider: &ProviderCore, coins: Vec<Address>) -> u64 {
        let mut balance = 0;

        for coin in coins {
            let coin = provider.get_coin(coin).await.unwrap();

            balance += coin.balance();
        }

        balance
    }

    #[tokio::test]
    async fn simple() {
        let (address, _) = prepare_account(3).await;

        let provider = ProviderCore::new(Arc::new(Client::new_localhost()));

        let payment = provider
            .get_gas_payment_for(address, FAUCET_AIRDROP, None)
            .await
            .unwrap();

        let balance = get_balance(&provider, payment).await;
        assert!(balance >= FAUCET_AIRDROP);

        let err = provider
            .get_gas_payment_for(address, 10 * FAUCET_AIRDROP, None)
            .await
            .unwrap_err();

        assert!(matches!(err, ProviderError::InsufficientBalance { .. }));
    }

    #[tokio::test]
    async fn exclude_single_coin() {
        let (address, _) = prepare_account(3).await;

        let provider = ProviderCore::new(Arc::new(Client::new_localhost()));

        let first_coin_id = get_first_coin_id(&provider, address).await;

        let payment_coins = provider
            .get_gas_payment_for(address, FAUCET_AIRDROP, Some(vec![first_coin_id]))
            .await
            .unwrap();

        let cointains_excluded_coin = payment_coins.contains(&first_coin_id);
        let balance = get_balance(&provider, payment_coins).await;

        assert!(balance >= FAUCET_AIRDROP);
        assert!(!cointains_excluded_coin);
    }

    #[tokio::test]
    async fn exclude_all_coins_insufficient_balance() {
        let (address, _) = prepare_account(3).await;

        let provider = ProviderCore::new(Arc::new(Client::new_localhost()));
        let balance = Client::new_localhost()
            .balance(address, None)
            .await
            .unwrap()
            .unwrap();

        let all_coins = provider
            .get_gas_payment_for(address, balance as u64, None)
            .await
            .unwrap();

        let err = provider
            .get_gas_payment_for(address, 1, Some(all_coins))
            .await
            .unwrap_err();

        assert!(matches!(err, ProviderError::InsufficientBalance {
            available,
            ..
        } if available == 0));
    }

    #[tokio::test]
    async fn exclude_none_equivalent_to_no_exclusion() {
        let (address, _) = prepare_account(3).await;

        let provider = ProviderCore::new(Arc::new(Client::new_localhost()));

        let payment_coins_none = provider
            .get_gas_payment_for(address, FAUCET_AIRDROP, None)
            .await
            .unwrap();

        let payment_coins_empty = provider
            .get_gas_payment_for(address, FAUCET_AIRDROP, Some(vec![]))
            .await
            .unwrap();

        assert_eq!(payment_coins_none, payment_coins_empty);
    }

    #[tokio::test]
    async fn exclude_nonexistent_coin() {
        let (address, _) = prepare_account(3).await;

        let provider = ProviderCore::new(Arc::new(Client::new_localhost()));

        let fake_coin_id = Address::ZERO;

        let payment_coins = provider
            .get_gas_payment_for(address, FAUCET_AIRDROP, Some(vec![fake_coin_id]))
            .await
            .unwrap();

        let balance = get_balance(&provider, payment_coins).await;

        assert!(balance >= FAUCET_AIRDROP);
    }

    const BALANCE_OFFSET: usize = 44;

    // kinda dirty hack
    fn create_test_coin(balance: u64) -> Coin<'static> {
        let mut bytes = SUI_COIN_TEMPLATE.to_vec();
        inject_balance_into_bytes(&mut bytes, balance);

        let obj = bcs::from_bytes::<Object>(&bytes).unwrap();

        let coin = Coin::try_from_object(&obj).unwrap();

        coin.into_owned()
    }

    fn inject_balance_into_bytes(bytes: &mut [u8], balance: u64) {
        let balance_bytes = balance.to_le_bytes();
        let end_position = (BALANCE_OFFSET + balance_bytes.len()).min(bytes.len());

        for (i, &byte) in balance_bytes.iter().enumerate() {
            if BALANCE_OFFSET + i < end_position {
                bytes[BALANCE_OFFSET + i] = byte;
            }
        }
    }

    #[test]
    fn select_coins_exact_match() {
        let coins = vec![
            create_test_coin(100),
            create_test_coin(50),
            create_test_coin(25),
        ];

        let selected = ProviderCore::select_coins_for_budget(coins, 100);

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].balance(), 100);
    }

    #[test]
    fn select_coins_multiple_needed() {
        let coins = vec![
            create_test_coin(30),
            create_test_coin(50),
            create_test_coin(20),
        ];

        let selected = ProviderCore::select_coins_for_budget(coins, 80);

        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].balance(), 50);
        assert_eq!(selected[1].balance(), 30);
        assert_eq!(ProviderCore::balance_in_coins(&selected), 80);
    }

    #[test]
    fn select_coins_sorts_by_largest_first() {
        let coins = vec![
            create_test_coin(10),
            create_test_coin(100),
            create_test_coin(50),
        ];

        let selected = ProviderCore::select_coins_for_budget(coins, 60);

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].balance(), 100);
    }

    #[test]
    fn select_coins_insufficient_balance() {
        let coins = vec![create_test_coin(30), create_test_coin(20)];

        let selected = ProviderCore::select_coins_for_budget(coins, 100);

        assert_eq!(selected.len(), 2);
        assert_eq!(ProviderCore::balance_in_coins(&selected), 50);
    }

    #[test]
    fn select_coins_empty_input() {
        let coins = vec![];
        let selected = ProviderCore::select_coins_for_budget(coins, 50);

        assert!(selected.is_empty());
    }

    #[test]
    fn select_coins_zero_budget() {
        let coins = vec![create_test_coin(100), create_test_coin(50)];

        let selected = ProviderCore::select_coins_for_budget(coins, 0);

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].balance(), 100);
    }

    #[test]
    fn balance_in_coins_empty() {
        let coins: Vec<Coin> = vec![];

        assert_eq!(ProviderCore::balance_in_coins(&coins), 0);
    }

    #[test]
    fn balance_in_coins_single() {
        let coins = vec![create_test_coin(150)];

        assert_eq!(ProviderCore::balance_in_coins(&coins), 150);
    }

    #[test]
    fn balance_in_coins_multiple() {
        let coins = vec![
            create_test_coin(100),
            create_test_coin(50),
            create_test_coin(25),
        ];

        assert_eq!(ProviderCore::balance_in_coins(&coins), 175);
    }
}
