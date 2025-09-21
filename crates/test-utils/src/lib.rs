use std::{
    env,
    fmt::{Display, Formatter, Result},
    str::FromStr,
    time::{Duration, Instant},
};

use gas_provider_common::{ClientResult, ParallelClient};
use log::info;
use rand::Rng;
use sui_crypto::secp256k1::Secp256k1PrivateKey;
use sui_graphql_client::faucet::{FaucetClient, RequestStatus};
use sui_sdk_types::{Address, ExecutionStatus, Identifier};
use sui_transaction_builder::{Function, TransactionBuilder};
use tokio::time::sleep;

const LOG_TARGET: &str = "gas_provider::test";

pub struct TestSummary {
    pub total_duration: Duration,
    pub expected_success: u32,
    pub avg_success_duration: Duration,
    pub expected_failure: u32,
    pub avg_failure_duration: Duration,
    pub unexpected_success: u32,
    pub unexpected_failure: u32,
    pub unrecoverable: u32,
    pub total_txs: usize,
}

impl Display for TestSummary {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        let throughput = self.total_txs as f64 / self.total_duration.as_secs_f64();
        let recovery_rate =
            (self.expected_success + self.expected_failure) as f64 / self.total_txs as f64 * 100.0;

        write!(
            f,
            "\n===== Mixed Test Summary =====\n\
             Total execution time: {:.3}s\n\
             Expected results:\n\
             - Success: {} (avg: {:.3}s)\n\
             - Failure: {} (avg: {:.3}s)\n\
             Unexpected results:\n\
             - Success: {}\n\
             - Failure: {}\n\
             - Unrecovarable Failure: {}\n\
             Overall throughput: {:.2} tx/s\n\
             Pool resilience: {:.1}% recovery rate\n\
             ================================",
            self.total_duration.as_secs_f64(),
            self.expected_success,
            self.avg_success_duration.as_secs_f64(),
            self.expected_failure,
            self.avg_failure_duration.as_secs_f64(),
            self.unexpected_success,
            self.unexpected_failure,
            self.unrecoverable,
            throughput,
            recovery_rate
        )
    }
}

pub async fn prepare_account(request_count: usize) -> (Address, Secp256k1PrivateKey) {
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

pub fn get_package_id() -> String {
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

pub fn create_failing_tx() -> TransactionBuilder {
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

pub async fn test_mixed_success_failure(
    client: &impl ParallelClient,
    total_txs: usize,
    failure_rate: (u32, u32),
) -> TestSummary {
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
    let mut unrecoverable = 0;
    let mut total_success_duration = Duration::from_secs(0);
    let mut total_failure_duration = Duration::from_secs(0);

    for (tx_index, result, duration, should_fail) in results.into_iter() {
        match (result, should_fail) {
            (ClientResult::Ok(effects), false) if effects.status() == &ExecutionStatus::Success => {
                expected_success += 1;
                total_success_duration += duration;
            },
            (ClientResult::Ok(effects), true) if effects.status() == &ExecutionStatus::Success => {
                unexpected_success += 1;
                log::warn!(
                    target: LOG_TARGET,
                    "Transaction {} unexpectedly succeeded in {:.3}s",
                    tx_index,
                    duration.as_secs_f64()
                );
            },
            (ClientResult::Recoverable(_), true) | (ClientResult::Ok(_), true) => {
                expected_failure += 1;
                total_failure_duration += duration;
            },
            (ClientResult::Ok(_), false) | (ClientResult::Recoverable(_), false) => {
                unexpected_failure += 1;
                log::error!(
                    target: LOG_TARGET,
                    "Transaction {} unexpectedly failed in {:.3}s",
                    tx_index,
                    duration.as_secs_f64()
                );
            },
            (ClientResult::Unrecoverable(_), _) => {
                unrecoverable += 1;
                log::error!(
                    target: LOG_TARGET,
                    "Transaction {} uncrecovarably failed in {:.3}s",
                    tx_index,
                    duration.as_secs_f64()
                );
            },
        }
    }

    let total_duration = overall_start.elapsed();
    let avg_success_duration = if expected_success > 0 {
        total_success_duration / expected_success
    } else {
        Duration::from_secs(0)
    };
    let avg_failure_duration = if expected_failure > 0 {
        total_failure_duration / expected_failure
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
          - Unrecovarable Failure: {}\n\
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
        unrecoverable,
        total_txs as f64 / total_duration.as_secs_f64(),
        (expected_success + expected_failure) as f64 / total_txs as f64 * 100.0
    );

    TestSummary {
        total_duration,
        expected_success,
        avg_success_duration,
        expected_failure,
        avg_failure_duration,
        unexpected_success,
        unexpected_failure,
        unrecoverable,
        total_txs,
    }
}
