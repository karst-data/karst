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

## Install & Build

Install the standalone `karst` binary onto your `$PATH` (no `cargo run` needed):

```sh
# Install via Nix profile (recommended)
nix profile install github:karst-data/karst
# Or from a local checkout:
nix profile install .

# Build locally into ./result/bin/karst or run ephemeral via Nix
nix build
nix run . -- --help

# Or install via Cargo inside the Nix dev shell
nix develop -c cargo install --path crates/karst-cli --locked
```

## Quickstart

Run builds, checks, and tests inside the Nix development shell (which puts `target/release` and `target/debug` on `PATH`):

```sh
nix develop -c cargo test --workspace
nix develop -c cargo clippy --workspace --all-targets -- -D warnings
nix build
```

### Common CLI Commands

```sh
# All commands below run with `karst` on PATH (or substitute `cargo run -q -p karst-cli -- ...` before installing).
karst --version
# Scaffold a project, inspect model DAG (full or subgraph), plan, and trace column lineage
# See also `examples/multi_tenant/` for `[vars]` and `[environments.<env>.vars]` templating.
karst init my_project
karst dag examples/lakehouse [--select +orders_daily_mv] [--env <env>] [--var KEY=VAL] [--dot | --json]
karst docs examples/lakehouse [--select <sel>] [--env <env>] [--var KEY=VAL] [--format <md|json>] [--out catalog.md]
karst inspect examples/lakehouse [--model <name>] [--env <env>] [--var KEY=VAL] [--json]
karst validate examples/lakehouse [--env prod] [--var KEY=VAL] [--plugin /path/to/plugin.wasm] [--json]
karst ci-check examples/lakehouse [--env prod] [--var KEY=VAL] [--plugin /path/to/plugin.wasm] [--check-fmt] [--json]
karst impact examples/lakehouse --changed macros/math.sql [--env prod] [--var KEY=VAL] [--json]
karst lint examples/lakehouse [--doris-policy] [--forbid-types jsonb,variant] [--env <env>] [--var KEY=VAL] [--strict] [--json]
karst stats examples/lakehouse [--env prod] [--var KEY=VAL] [--json]
karst plan examples/lakehouse [--state karst.db] [--env <env>] [--var KEY=VAL] [--select silver.orders+] [--live-ddl-dir ddls/] [--restate]
karst explain examples/lakehouse [--select <sel>] [--state karst.db] [--env <env>] [--var KEY=VAL] [--json]
karst plan examples/lakehouse --plugin /path/to/plugin.wasm
karst lineage examples/lakehouse <model>.<column> [--upstream | --downstream | --both] [--env <env>] [--var KEY=VAL] [--json]
karst render examples/lakehouse [--state karst.db] [--env <env>] [--var KEY=VAL] [--select <sel>] [--live-ddl-dir ddls/]

# Execute, apply (with optional TTL, subgraph selection, online-alter, or restate), inspect, rollback, and GC
karst apply examples/lakehouse --state karst.db [--env pr_42 --ttl 3600] [--select <sel>] [--live-ddl-dir ddls/] [--restate] --dry-run
karst status --state postgres://postgres:secret@127.0.0.1:5432/karst --env prod
karst envs --state karst.db
karst diff --state karst.db --from prod --to pr_99 [--json]
karst table-diff --source prod.orders --target pr_99.orders --key order_id [--columns amount,status] <--render-only | --dry-run> [--json]
karst history --state karst.db --env prod --limit 20
karst rollback --state karst.db --env pr_42 --dry-run
karst expire-env --state karst.db --env pr_42
karst gc --state karst.db --keep-recent 3 --dry-run
karst test examples/lakehouse [--env <env>] [--var KEY=VAL] --render-only
karst audit examples/lakehouse [--model <name>] [--env <env>] [--var KEY=VAL] [--state karst.db] <--render-only | --dry-run | --doris-host <h>> [--json]

# Catalog sync (Gravitino, live Doris, or offline DDL/Atlas HCL/Proto dirs), drift, Stream Load, dialects, Temporal steps, and WASM plugins
karst catalog-sync --gravitino <url> --metalake <ml> --catalog <cat> --schema <sch>
karst catalog-sync [--ddl-dir platform_ddl/]... [--atlas-hcl-dir schemas/]... [--proto-dir proto/]... --var TENANT_SLUG=acme --var TENANT_BUCKETS=8 [--iceberg-catalog azra_lake] [--jdbc-catalog clinical_oltp] --out catalog.toml
karst drift examples/lakehouse --model <name> [--env <env>] [--var KEY=VAL] <--live-ddl <sql_file> | --doris-host <h> | --proto-dir <dir> | --atlas-hcl-dir <dir> | --contract-catalog <toml>> [--strict] [--json]
karst drift --proto-dir proto/ --ddl-dir ddls/ --var TENANT_SLUG=acme [--ignore-tables <csv>] [--strict] [--json]
karst stream-load data.csv --database <db> --table <tbl> --fe-host <h> [--dry-run]
karst fmt examples/lakehouse/models [--check | --write]
karst transpile query.sql --from <postgres|spark|hive|trino|snowflake|bigquery|clickhouse|duckdb|mysql|redshift|tsql|oracle|databricks|sqlite|starrocks|doris> --explain
karst migrate legacy_sql_dir/ --from snowflake --out migrated_dir/ [--dry-run] [--json]
karst plugin inspect /path/to/plugin.wasm
karst export-steps examples/lakehouse --env prod --state karst.db [--select <sel>] [--live-ddl-dir ddls/] --workflow-id env-apply-prod
karst exec-step --payload step.json [--project examples/lakehouse] --dry-run
karst cancel-step --connection-id 42 --dry-run
karst lsp
```

### Editor Integration

- **VS Code:** See [editors/vscode/README.md](editors/vscode/README.md) (`karst-sql` `.ksql` / `.sql` client launching `karst lsp`).
- **Neovim (0.11+ / 0.9+):** Load [editors/neovim/karst_lsp.lua](editors/neovim/karst_lsp.lua) to attach `karst lsp` on `karst.toml` workspaces.

### Local Backing Services (`docker-compose.yml`)

```sh
docker compose up -d
karst apply examples/lakehouse --state postgres://karst:karst@127.0.0.1:5432/karst --dry-run
```
