# Karst

A pure-Rust (`edition = "2021"`, zero external crates.io dependencies) SQL compiler, dialect transpiler, and state-aware virtual-environment transformation engine for Apache Doris 4.x, Apache Gravitino, and Apache Iceberg, orchestrated with Temporal.

## Workspace Architecture

### Rust Crates (`crates/`)

| Crate | Purpose |
| --- | --- |
| `karst-syntax` | Pure-Rust SQL lexer, parser, AST, and formatter supporting `.ksql` annotations, multi-tenant `${VAR}` templates, Doris 4.x admin/cluster DDL (`WORKLOAD GROUP`/`USER`/`GRANT`/`CATALOG`), multi-dialect syntax, and postfix `::TYPE` casts |
| `karst-semantics` | Logical type system, schema binding, column-level lineage tracing, and semantic validation |
| `karst-dialects` | Multi-dialect transpiler (`spark`, `hive`, `postgres`, `trino`, `snowflake`, `bigquery`, `clickhouse`, `duckdb`, `mysql`, `redshift`, `tsql`, `oracle`, `databricks`, `sqlite`, `starrocks` -> Apache Doris 4.x) |
| `karst-core` | Project loader, macro expansion (`expand_query_with_plugins`), SHA-256 content-addressed fingerprinting, DAG construction, and topological execution planning |
| `karst-state` | `StateStore` trait with `SqliteStateStore` and pure-Rust PostgreSQL Wire Protocol v3.0 `PostgresStateStore` (`BEGIN`/`FOR UPDATE` concurrency control, watermarks, epoch fencing) |
| `karst-catalog-gravitino` | Apache Gravitino & Iceberg REST catalog client and `catalog-sync` metadata synchronization |
| `karst-adapter-doris` | Apache Doris 4.x DDL/DML SQL rendering, `drift` detection against live DDL, and execution helpers |
| `karst-exec` | `LocalExecutor` step runner, data quality audit execution, and CTE unit test runner |
| `karst-wasm` | Pure-Rust WASM 1.0 interpreter, ABI v1 host bindings (`WasmPlugin`, `WasmPluginSet`), Tier-1 plan linting (`lint_plan`), and Tier-2 macro evaluation (`eval_macro`) |
| `karst-lsp` | Pure-Rust Language Server Protocol server over stdio (diagnostics, formatting, hover for models/`${VAR}`/catalog tables, go-to-definition, completion, documentSymbol, references, prepareRename, rename, workspaceSymbol, codeAction, semanticTokens, signatureHelp, foldingRange, inlayHint, documentHighlight, selectionRange, codeLens, callHierarchy, documentLink, linkedEditingRange) |
| `karst-cli` | `karst` CLI binary exposing compilation, planning, execution, transpilation, LSP, and plugin subcommands |

### Temporal Orchestrator (`temporal/go/`)

Reference Go SDK worker package wrapping Karst's `export-steps` / `exec-step` contract:

- `EnvApplyWorkflow`: Executes plan steps sequentially in topological order, enforces `MaximumAttempts = 1` when `!RetrySafe`, and halts before promotion on failure. Callers should launch with workflow ID `env-apply-<env>` for single-writer serialization per environment.
- `EnvGcWorkflow`: Runs scheduled garbage collection sweeps via `karst exec-step`.
- `ExecStepActivity`: Serializes step payloads to JSON, emits heartbeats every 15s, and invokes `karst exec-step`.

See [temporal/go/README.md](temporal/go/README.md) for usage details.

## Quickstart

Run builds, checks, and tests inside the Nix development shell:

```sh
nix develop -c cargo test --workspace
nix develop -c cargo clippy --workspace --all-targets -- -D warnings
nix build
```

### Common CLI Commands

```sh
# Scaffold a project, inspect model DAG (full or subgraph), plan, and trace column lineage
# See also `examples/multi_tenant/` for `[vars]` and `[environments.<env>.vars]` templating.
cargo run -q -p karst-cli -- init my_project
cargo run -q -p karst-cli -- dag examples/lakehouse [--select +orders_daily_mv] [--env <env>] [--var KEY=VAL] [--dot | --json]
cargo run -q -p karst-cli -- docs examples/lakehouse [--select <sel>] [--env <env>] [--var KEY=VAL] [--format <md|json>] [--out catalog.md]
cargo run -q -p karst-cli -- inspect examples/lakehouse [--model <name>] [--env <env>] [--var KEY=VAL] [--json]
cargo run -q -p karst-cli -- validate examples/lakehouse [--env prod] [--var KEY=VAL] [--plugin /path/to/plugin.wasm] [--json]
cargo run -q -p karst-cli -- ci-check examples/lakehouse [--env prod] [--var KEY=VAL] [--plugin /path/to/plugin.wasm] [--check-fmt] [--json]
cargo run -q -p karst-cli -- impact examples/lakehouse --changed macros/math.sql [--env prod] [--var KEY=VAL] [--json]
cargo run -q -p karst-cli -- lint examples/lakehouse [--doris-policy] [--forbid-types jsonb,variant] [--env <env>] [--var KEY=VAL] [--strict] [--json]
cargo run -q -p karst-cli -- stats examples/lakehouse [--env prod] [--var KEY=VAL] [--json]
cargo run -q -p karst-cli -- plan examples/lakehouse [--state karst.db] [--env <env>] [--var KEY=VAL] [--select silver.orders+] [--live-ddl-dir ddls/] [--restate]
cargo run -q -p karst-cli -- explain examples/lakehouse [--select <sel>] [--state karst.db] [--env <env>] [--var KEY=VAL] [--json]
cargo run -q -p karst-cli -- plan examples/lakehouse --plugin /path/to/plugin.wasm
cargo run -q -p karst-cli -- lineage examples/lakehouse <model>.<column> [--upstream | --downstream | --both] [--env <env>] [--var KEY=VAL] [--json]
cargo run -q -p karst-cli -- render examples/lakehouse [--state karst.db] [--env <env>] [--var KEY=VAL] [--select <sel>] [--live-ddl-dir ddls/]

# Execute, apply (with optional TTL, subgraph selection, online-alter, or restate), inspect, rollback, and GC
cargo run -q -p karst-cli -- apply examples/lakehouse --state karst.db [--env pr_42 --ttl 3600] [--select <sel>] [--live-ddl-dir ddls/] [--restate] --dry-run
cargo run -q -p karst-cli -- status --state postgres://postgres:secret@127.0.0.1:5432/karst --env prod
cargo run -q -p karst-cli -- envs --state karst.db
cargo run -q -p karst-cli -- diff --state karst.db --from prod --to pr_99 [--json]
cargo run -q -p karst-cli -- table-diff --source prod.orders --target pr_99.orders --key order_id [--columns amount,status] <--render-only | --dry-run> [--json]
cargo run -q -p karst-cli -- history --state karst.db --env prod --limit 20
cargo run -q -p karst-cli -- rollback --state karst.db --env pr_42 --dry-run
cargo run -q -p karst-cli -- expire-env --state karst.db --env pr_42
cargo run -q -p karst-cli -- gc --state karst.db --keep-recent 3 --dry-run
cargo run -q -p karst-cli -- test examples/lakehouse [--env <env>] [--var KEY=VAL] --render-only
cargo run -q -p karst-cli -- audit examples/lakehouse [--model <name>] [--env <env>] [--var KEY=VAL] [--state karst.db] <--render-only | --dry-run | --doris-host <h>> [--json]

# Catalog sync (Gravitino, live Doris, or offline DDL/Atlas HCL/Proto dirs), drift, Stream Load, dialects, Temporal steps, and WASM plugins
cargo run -q -p karst-cli -- catalog-sync --gravitino <url> --metalake <ml> --catalog <cat> --schema <sch>
cargo run -q -p karst-cli -- catalog-sync [--ddl-dir platform_ddl/]... [--atlas-hcl-dir schemas/]... [--proto-dir proto/]... --var TENANT_SLUG=acme --var TENANT_BUCKETS=8 [--iceberg-catalog azra_lake] [--jdbc-catalog clinical_oltp] --out catalog.toml
cargo run -q -p karst-cli -- drift examples/lakehouse --model <name> [--env <env>] [--var KEY=VAL] <--live-ddl <sql_file> | --doris-host <h> | --proto-dir <dir> | --atlas-hcl-dir <dir> | --contract-catalog <toml>> [--strict] [--json]
cargo run -q -p karst-cli -- drift --proto-dir proto/ --ddl-dir ddls/ --var TENANT_SLUG=acme [--strict] [--json]
cargo run -q -p karst-cli -- stream-load data.csv --database <db> --table <tbl> --fe-host <h> [--dry-run]
cargo run -q -p karst-cli -- fmt examples/lakehouse/models [--check | --write]
cargo run -q -p karst-cli -- transpile query.sql --from <postgres|spark|hive|trino|snowflake|bigquery|clickhouse|duckdb|mysql|redshift|tsql|oracle|databricks|sqlite|starrocks|doris> --explain
cargo run -q -p karst-cli -- migrate legacy_sql_dir/ --from snowflake --out migrated_dir/ [--dry-run] [--json]
cargo run -q -p karst-cli -- plugin inspect /path/to/plugin.wasm
cargo run -q -p karst-cli -- export-steps examples/lakehouse --env prod --state karst.db [--select <sel>] [--live-ddl-dir ddls/] --workflow-id env-apply-prod
cargo run -q -p karst-cli -- exec-step --payload step.json [--project examples/lakehouse] --dry-run
cargo run -q -p karst-cli -- cancel-step --connection-id 42 --dry-run
cargo run -q -p karst-cli -- lsp
```

### Editor Integration

- **VS Code:** See [editors/vscode/README.md](editors/vscode/README.md) (`karst-sql` `.ksql` / `.sql` client launching `karst lsp`).
- **Neovim (0.11+ / 0.9+):** Load [editors/neovim/karst_lsp.lua](editors/neovim/karst_lsp.lua) to attach `karst lsp` on `karst.toml` workspaces.

### Local Backing Services (`docker-compose.yml`)

```sh
docker compose up -d
karst apply examples/lakehouse --state postgres://karst:karst@127.0.0.1:5432/karst --dry-run
```
