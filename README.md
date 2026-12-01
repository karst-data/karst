# karst

A Rust SQL compiler frontend and state-aware virtual-environment transformation engine built for **Apache Doris 4.x**, **Apache Gravitino**, and **Apache Iceberg**, orchestrated by **Temporal**.

## Workspace Layout

```text
crates/
├── karst-syntax      # Lexer (spans, trivia, /*+ ... */ hints), Doris 4.x + Iceberg + @macro parser, formatter
├── karst-semantics   # 4-part catalog refs, canonical DataType & drift guards, hint classification, CTE-aware deps, binder, diff
├── karst-core        # Project loader, Tier-1 @macro expander, topological DAG & safety guards, 3-way hashing, ExecutionPlan, lineage, renderer
├── karst-state       # 5-table SQLite StateStore, coalesced UTC interval algebra, env_epoch fencing, watermark & GC guards
└── karst-cli         # CLI: parse, fmt, deps, check, dag, plan, apply, status, lineage, render
docs/
└── ARCHITECTURE.md   # Full Architecture RFC (compiler, macros/WASM, hybrid lifecycle, StateStore, Temporal)
examples/
└── lakehouse/        # Sample Doris internal, Gravitino Iceberg, HYBRID_TIERED, and MTMV models + catalog.toml
```

## Quickstart

Inside the Nix dev shell (`nix develop`):

```sh
cargo test --workspace
cargo run -p karst-cli -- parse examples/lakehouse/models/silver_orders.sql
cargo run -p karst-cli -- fmt examples/lakehouse/models/gold_orders_mv.sql
cargo run -p karst-cli -- deps examples/lakehouse/models/gold_events_hybrid.sql
cargo run -p karst-cli -- check examples/lakehouse/models/silver_orders.sql
cargo run -p karst-cli -- dag examples/lakehouse
cargo run -p karst-cli -- plan examples/lakehouse --json
cargo run -p karst-cli -- lineage examples/lakehouse orders_daily_mv.total_avg_price
cargo run -p karst-cli -- render examples/lakehouse --env prod
cargo run -p karst-cli -- apply examples/lakehouse --env dev --state /tmp/karst.db --dry-run
cargo run -p karst-cli -- plan examples/lakehouse --env dev --state /tmp/karst.db
cargo run -p karst-cli -- status --state /tmp/karst.db --env dev
```

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full system specification.
