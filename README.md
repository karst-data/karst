# karst

A Rust SQL compiler frontend and state-aware virtual-environment transformation engine built for **Apache Doris 4.x**, **Apache Gravitino**, and **Apache Iceberg**, orchestrated by **Temporal**.

## Workspace Layout

```text
crates/
├── karst-syntax      # Lexer (spans, trivia, /*+ ... */ hints), Doris 4.x + Iceberg + @macro parser, formatter
├── karst-semantics   # 4-part catalog refs, canonical DataType & drift guards, hint classification, CTE-aware deps
└── karst-cli         # CLI: parse, fmt, deps, check
docs/
└── ARCHITECTURE.md   # Full Architecture RFC (compiler, macros/WASM, hybrid lifecycle, StateStore, Temporal)
examples/
└── lakehouse/        # Sample Doris internal, Gravitino Iceberg, HYBRID_TIERED, and MTMV models
```

## Quickstart

Inside the Nix dev shell (`nix develop`):

```sh
cargo test --workspace
cargo run -p karst-cli -- parse examples/lakehouse/models/silver_orders.sql
cargo run -p karst-cli -- fmt examples/lakehouse/models/gold_orders_mv.sql
cargo run -p karst-cli -- deps examples/lakehouse/models/gold_events_hybrid.sql
cargo run -p karst-cli -- check examples/lakehouse/models/silver_orders.sql
```

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full system specification.
