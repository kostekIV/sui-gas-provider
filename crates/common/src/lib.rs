use sui_graphql_client::error::Error as SuiError;
use sui_sdk_types::Address;
use thiserror::Error;

mod client;

pub use client::{ClientResult, ParallelClient};

pub const SUI_COIN_TYPE: &str = "0x2::coin::Coin<0x2::sui::SUI>";

#[derive(Error, Debug)]
pub enum ProviderError {
    #[error("{0:?}")]
    SuiClient(#[from] SuiError),
    #[error("Insufficient balance: required {required}, available {available}")]
    InsufficientBalance { required: u64, available: u64 },
    #[error("Object not found for coin ID {object_id}")]
    ObjectNotFound { object_id: Address },
    #[error("Reference gas price not available")]
    ReferenceGasPriceUnavailable,
    #[error("Transaction build failed: {0}")]
    TransactionBuildError(String),
    #[error("Transaction signing failed: {0}")]
    TransactionSigningError(String),
    #[error("Transaction execution failed")]
    TransactionExecutionFailed,
    #[error("{0}")]
    Custom(String),
    #[error("No coins available for operation")]
    NoCoinsAvailable,
}

pub type ProviderResult<T> = Result<T, ProviderError>;
pub type Balance = u64;
