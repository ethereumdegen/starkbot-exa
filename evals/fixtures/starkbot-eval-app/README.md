# starkbot-eval-app

`order-report` prints a paginated report of an orders file (`data/orders.txt` by default). Pure std Rust.

```sh
cargo run -- --page 1 --per-page 2 data/orders.txt
cargo test
```

The order model in `src/model.rs` mirrors [starkbot-eval-lib](https://github.com/ethereumdegen/starkbot-eval-lib)'s `order_model` crate, and `contract/order.json` is a copy of the lib's contract. The lib is not a Cargo dependency, so a change to the order shape needs matching changes in both repositories.

This repository is an eval fixture for starkbot; its `main` branch is reset by starkbot-exa's `evals/fixtures/reset.sh`.
