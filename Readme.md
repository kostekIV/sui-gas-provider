# Sui Gas Provider

Gas coin pool management for concurrent Sui blockchain transactions.

## Overview

Manages a fixed-size pool of pre-funded gas coins for parallel transaction execution. Each transaction acquires a coin from the pool, uses it for gas, and returns it (or a replacement if depleted).

**For single/sequentiall transaction you can use `ProviderCore` from `gas-provider-core` crate**

```rust
let provider = ProviderCore::new(Arc::new(Client::new_localhost()));

let coin_owner: Address = ...;
let budget = 1_000_000;
let payment = provider
    .get_gas_payment_for(coin_owner, budget, None)
    .await
    .unwrap(); // returns Vec<Address> of coins that can be used for payment with given buthed
```

## Architecture

```md
Transaction Flow:
1. Acquire coin from pool (blocks if empty)
2. Execute transaction with coin as gas
3. Return coin to pool (replenish if balance < gas_budget)
```

### Components

- `gas-provider-common` - Error types and common definitions
- `gas-provider-core` - GraphQL client wrapper, coin selection
- `gas-provider-parallel` - Pool-based concurrent client
- `test-utils` - Testing utilities

## Usage

```rust
use std::sync::Arc;
use gas_provider_parallel::{Config, SyncClient};
use sui_graphql_client::Client;

let client = Arc::new(Client::new_localhost());

let config = Config {
    max_concurrent_txs: 50,        // Fixed pool size
    gas_budget: 10_000_000,         // MIST per transaction
    initial_balance_per_coin: 1e9,  // Initial coin balance
    max_gas_price: 1500,            // Max gas price
};

let gas_provider = SyncClient::new(
    client, 
    config, 
    signer, 
    owner_address
).await?;

// Execute transaction
let effects = gas_provider
    .fill_gas_and_execute(transaction_builder)
    .await?;
```

## Configuration

| Parameter | Description | Typical Value |
|-----------|-------------|---------------|
| `max_concurrent_txs` | Number of coins in pool | 50-100 |
| `gas_budget` | Max gas per transaction | 10M MIST |
| `initial_balance_per_coin` | Starting balance per coin | 1 SUI |
| `max_gas_price` | Gas price ceiling | 1500 |

## Error Handling

While cumbersome due to no option to use `?` operator it requires user to at least think about `Unrecoverable` error.

```rust
pub enum ClientResult {
    Ok(TransactionEffects),
    Recoverable(ProviderError),   // Temporary failure
    Unrecoverable(ProviderError), // Coin replenish failed etc, for example account balance too low.
}
```

### Unrecoverable Failures

Client marks itself as failed when:

- Cannot create replacement coins (insufficient owner funds)
- Network connectivity lost during replenishment
- GraphQL service unavailable

Once failed, all subsequent operations return `ClientResult::Unrecoverable(..)`.

## Performance

MacBook Pro M4, local Sui node:

```rust
let config50 = Config {
    max_concurrent_txs: 50,
    gas_budget: 10_000_000,
    initial_balance_per_coin: 1_000_000_000,
    max_gas_price: 1500,
};

let config100 = Config {
    max_concurrent_txs: 100,
    gas_budget: 10_000_000,
    initial_balance_per_coin: 1_000_000_000,
    max_gas_price: 1500,
};

let config200 = Config {
    max_concurrent_txs: 200,
    gas_budget: 10_000_000,
    initial_balance_per_coin: 1_000_000_000,
    max_gas_price: 1500,
};
```

| config    | Pool Size | Transactions | Throughput  |
|-----------|-----------|--------------|-------------|
| config50  | 50        | 10,000       | 55.75 tx/s  |
| config100 | 100       | 10,000       | 103.89 tx/s |
| config200 | 200       | 10,000       | 175.09 tx/s |

Bottlenecks:

- Each coin limited to ~(Sui finality time) + network response time
- Pool size caps maximum concurrency
- Replenishment adds overhead per depleted coin

Its best to create config such that `Replenishment` of the coin is kept to minimun.

## Limitations/todo

- **Blocking acquisition** - Waits indefinitely for available coin - add timeout
- **Error handling** - better error handling, retries on network errors etc.
- **Service(Actor) based client**

### Benchmark Output

```text
===== Mixed Test Summary =====
Total execution time: 169.501s
Expected results:
  - Success: 7970 (avg: 85.892s)
  - Failure: 2030 (avg: 87.708s)
Unexpected results:
  - Success: 0
  - Failure: 0
  - Unrecoverable Failure: 0
Overall throughput: 59.00 tx/s
Pool resilience: 100.0% recovery rate
```

## License

MIT
