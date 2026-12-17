# Quickstart: official Rust SDK

The [hyperliquid-rust-sdk](https://github.com/hyperliquid-dex/hyperliquid-rust-sdk) needs no patch and no flag: `BaseUrl::Localhost` is `http://localhost:3001`, Shadowbook's default address. One SDK bug gets in the way, with a two-line workaround below.

Verified 2026-11-21 with `hyperliquid_rust_sdk` 0.6.0 against live mainnet data: `tools/compat/rust-sdk` passes 20/20 steps (info, orders, modify, cancel by oid and cloid, leverage, an IOC market order, fills, `orderStatus`, and the `orderUpdates`, `user` and `l2Book` websocket channels).

## 1. Start Shadowbook

```sh
cargo install shadowbook      # or: pip install shadowbook, or a release binary (see the README)
shadowbook serve              # live mainnet data on http://127.0.0.1:3001
```

## 2. Point the SDK at it

```rust
use ethers::signers::LocalWallet;
use hyperliquid_rust_sdk::{BaseUrl, ExchangeClient, InfoClient};

let wallet = LocalWallet::new(&mut ethers::core::rand::thread_rng()); // throwaway paper key
let info = InfoClient::new(None, Some(BaseUrl::Localhost)).await?;
let exchange = ExchangeClient::new(None, wallet, Some(BaseUrl::Localhost), None, None).await?;
```

The SDK signs for testnet whenever the URL is not mainnet's, which is what Shadowbook expects by default. A new address gets 10000 USDC on its first signed action or balance read.

## 3. `market_open` and `market_close` do not work on localhost

In 0.6.0 both match the client's URL against the two production URLs and return `Invalid base URL` for anything else, `BaseUrl::Localhost` included ([rust-sdk#202](https://github.com/hyperliquid-dex/hyperliquid-rust-sdk/issues/202)). Send what they would send instead, an IOC limit order through the mid:

```rust
use hyperliquid_rust_sdk::{ClientLimit, ClientOrder, ClientOrderRequest};

let mid: f64 = info.all_mids().await?["BTC"].parse()?;
let order = ClientOrderRequest {
    asset: "BTC".into(),
    is_buy: true,
    reduce_only: false,
    limit_px: (mid * 1.05).round(),     // 5% slippage, like market_open; mind the tick rules
    sz: 0.001,
    cloid: None,
    order_type: ClientOrder::Limit(ClientLimit { tif: "Ioc".into() }),
};
exchange.order(order, None).await?;
```

To close, send the opposite side with `reduce_only: true`. A reduce-only IOC larger than the position is shrunk to it, as on mainnet.

## 4. Check it

From a checkout of the repository:

```sh
cd tools/compat/rust-sdk && cargo run --release -- http://localhost:3001
```

Then `shadowbook scope` shows the session, and `shadowbook report` its numbers.
