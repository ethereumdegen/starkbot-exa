# starkbot-eval-lib

Order model (`order_model` crate): `Order`, `LineItem`, `Order::to_json`, `Order::summary` and `format_cents`. Pure std Rust.

`contract/order.json` describes the JSON produced by `Order::to_json`. [starkbot-eval-app](https://github.com/ethereumdegen/starkbot-eval-app) mirrors this model and keeps a copy of the contract, so a change to the order shape needs matching changes in both repositories.

```sh
cargo test
```

This repository is an eval fixture for starkbot; its `main` branch is reset by starkbot-exa's `evals/fixtures/reset.sh`.
