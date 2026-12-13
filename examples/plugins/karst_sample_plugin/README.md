# `karst_sample_plugin` (`wasm32-unknown-unknown`)

Reference pure-Rust WebAssembly plugin targeting Karst Tier-2 ABI v1 (`wasmi` sandbox with zero host imports).

## Exports

- `karst_abi_version() -> i32` (`1`)
- `karst_alloc(len: i32) -> i32`
- `eval_macro(ptr, len) -> i64`: implements `@safe_pct(numerator, denominator)` using `CASE WHEN ... * 100.0`
- `generate_models(ptr, len) -> i64`: emits `lakehouse.gold.plugin_health_<env>`
- `lint_plan(ptr, len) -> i64`: inspects serialized `ExecutionPlan` JSON for `orders_daily_mv`

## Build & Inspect

```sh
cargo build --manifest-path examples/plugins/karst_sample_plugin/Cargo.toml \
  --target wasm32-unknown-unknown --release

karst plugin inspect \
  examples/plugins/karst_sample_plugin/target/wasm32-unknown-unknown/release/karst_sample_plugin.wasm

karst plan examples/lakehouse --env prod \
  --plugin examples/plugins/karst_sample_plugin/target/wasm32-unknown-unknown/release/karst_sample_plugin.wasm
```
