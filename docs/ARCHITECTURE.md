# karst Architecture RFC

**Status:** Phases 1–7 Implemented (12 pure-Rust crates; zero crates.io dependencies in compiler/core/LSP; pure-Rust `rustls`/`wasmi` at perimeter)  
**Target Engines:** Apache Doris 4.x+ (Nereids) & Apache Iceberg (via Apache Gravitino)  
**Orchestration:** Temporal (`EnvApplyWorkflow`, `PlanAndApplyWorkflow`, `MultiTenantApplyWorkflow`, `EnvGcWorkflow`) + local `LocalExecutor`

---

## 1. Goals & Scope

`karst` combines a compiler-grade SQL frontend (inspired by `sqlglot`, scoped to Doris 4.x + Iceberg first) with a state-aware virtual-environment transformation engine (inspired by `SQLMesh`, delegating scheduling, retries, and approval gates to Temporal).

### Explicit v0 Scope Fence
- No Jinja or dbt-project compatibility layer
- No Python model runner
- No custom cron scheduler/daemon (Temporal owns schedules, retries, and workflow durability)
- No web UI in v0 (CLI + JSON/Graphviz outputs + LSP-ready spans first)

---

## 2. 5-Stage Compiler Pipeline

Parsing is kept strictly separate from dialect semantics and catalog/network I/O:

```text
SQL text
  │
  ▼  [1. Lexer]  (karst-syntax)
Tokens + Byte Spans + TriviaStore + First-Class `/*+ ... */` Hints
  │
  ▼  [2. Pure Syntax Parser]  (karst-syntax)
Surface AST + Diagnostics (non-fatal error recovery, Doris 4.x admin/cluster DDL, multi-tenant `${VAR}` templates, zero I/O, LSP-ready)
  │
  ▼  [3. Semantic Binder]  (karst-semantics)
Resolved HIR (4-part TableRef, CatalogProvider, SELECT * expansion, canonical DataType, column lineage)
  │
  ▼  [4. Composable Dialect Rewrite Passes]  (karst-dialects: Spark, Hive, Postgres, Trino, Snowflake, BigQuery, ClickHouse, DuckDB, MySQL, Redshift, T-SQL, Oracle, Databricks, SQLite, StarRocks -> Doris 4.x)
Target-Normalized AST (date tokens, indexing, types, nulls)
  │
  ▼  [5. Unparser / Formatter]  (karst-syntax)
Canonical formatted SQL (with trivia) or normalized fingerprint SQL (without trivia)
```

### Doris 4.x Reference Oracle
`karst` targets Apache Doris 4.x+ (Nereids-only grammar). The local Doris Nereids ANTLR4 grammars serve as the specification and conformance oracle:
- `/Users/ab/code/doris/fe/fe-sql-parser/src/main/antlr4/org/apache/doris/nereids/DorisLexer.g4`
- `/Users/ab/code/doris/fe/fe-sql-parser/src/main/antlr4/org/apache/doris/nereids/DorisParser.g4`

### Lexer Trivia & Hints Split
- **Trivia comments** (`-- ...`, `# ...`, `/* ... */` without `+`): stored in a `TriviaStore` side-table anchored to adjacent token indices. Preserved by `karst fmt` and stripped during AST normalization/hashing.
- **Execution/Optimizer hints** (`/*+ SET_VAR(...) */`, `/*+ LEADING(...) */`, `/*+ BROADCAST */`, `/*+ SHUFFLE */`): parsed as first-class AST nodes on `Select` / joins.

---

## 3. Macro Architecture

`karst` uses one call syntax (`@name(...)`) backed by two hermetic tiers:

### Tier 1: AST-Native SQL Macros (Default, Zero Compile Step)
- Built-in variables & structural primitives: `@start_ts`, `@end_ts`, `@start_ds`, `@end_ds`, `@env`, `@this_model`, `@if(...)`, `@each(...)`.
- User-defined pure-SQL macros:
  ```sql
  MACRO safe_div(num, den) AS
    CASE WHEN @den = 0 OR @den IS NULL THEN NULL ELSE @num / @den END;
  ```
- Parsed into the AST, preserving exact source spans and deterministic hashing.

### Tier 2: Pure-Rust WASM Plugin ABI (`abi_version = 1`, `karst-wasm`)
Sandboxed `wasmi`-backed WASM 1.0 interpreter with deterministic fuel metering and `.karst-cache/wasm/<sha256>.wasm` caching (`karst-wasm`) implementing any subset of 3 pure functions (JSON over linear memory):
1. `eval_macro(MacroRequest) -> MacroResponse { sql_fragment }` — host immediately parses and binds the returned SQL fragment through `karst-syntax`.
2. `generate_models(GenerateRequest) -> GenerateResponse { models: [{ virtual_path, sql }] }` — e.g., generating Doris/Iceberg staging models from Gravitino catalog tags.
3. `lint_plan(LintRequest) -> LintResponse { diagnostics }` — e.g., blocking `plan` when `pii`-tagged columns reach `gold` without masking.

Authoring ergonomics: transparent auto-compile cache (`.karst-cache/wasm/<sha256>.wasm`) for Rust/Go/TS plugins plus an optional bundled QuickJS-in-WASM runtime for zero-toolchain `.js`/`.ts` scripts.

---

## 4. Storage & Hybrid Lifecycle Matrix

`karst` treats Doris Internal OLAP, Gravitino-managed Iceberg, Doris Async Materialized Views, and Tiered Hybrid tables as first-class citizens in one DAG.

| Storage / Kind | Description | Write & Refresh Mechanics |
| :--- | :--- | :--- |
| **`DORIS`** | Doris Internal OLAP (`DUPLICATE`, `UNIQUE` MoW, `AGGREGATE` key, `STORAGE POLICY`, inverted/bloom indexes, `colocate_with`) | `FULL`, partition-aligned `INSERT OVERWRITE`, `UNIQUE KEY` MoW upsert, or `APPEND_MERGE` (`AGGREGATE KEY`) |
| **`ICEBERG`** | Gravitino-managed Iceberg (v2/v3, partition transforms `days`/`bucket`/`truncate`, `sort_order`) | Dynamic `INSERT OVERWRITE` by Iceberg partition; freshness tracked via Gravitino `current-snapshot-id`; Field-ID schema evolution |
| **`MATERIALIZED_VIEW`** | Doris Async `MATERIALIZED_VIEW` over Iceberg or Doris tables | Created with `BUILD DEFERRED REFRESH MANUAL`; Temporal calls `REFRESH MATERIALIZED VIEW ... PARTITION(...)` post-audit |
| **`HYBRID_TIERED`** | Hot Doris OLAP + Cold Gravitino Iceberg behind one unified `UNION ALL` virtual view | Supports `HOT_FIRST`, `COLD_FIRST`, `DUAL_WRITE`, `offload_after`, `retain_hot`, and `hot EXTERNAL (...)` (for Routine Load / Flink ingestion) |
| **`SCD_TYPE_2`** | Slowly changing dimensions (current in Doris MoW, history in Iceberg or Doris) | `valid_from` / `valid_to` maintenance across target tiers |

### `HYBRID_TIERED` Watermark Invariants
Each `HYBRID_TIERED` environment binding tracks a single `view_cutoff_ts`:
- Virtual view: `hot WHERE watermark >= view_cutoff_ts UNION ALL cold WHERE watermark < view_cutoff_ts`.
- **No gap / no overlap:** `view_cutoff_ts` advances to `T` in `PromoteEnvironment` only after `[old_cutoff, T)` is committed and audited in `intervals(snapshot_id, tier = 'cold')`.
- **No premature eviction:** `EvictHotPartitions(before = T)` is rejected unless `T <= view_cutoff_ts` and `cold` has 100% coverage up to `T`.
- **Automatic backfill routing:** Backfills `< view_cutoff_ts` route to `cold`; backfills `>= view_cutoff_ts` route to `hot` (and mark settled intervals past `offload_after` for re-offload).

### `WriteSemantics` & Temporal Retry Safety
Every `PlanStep` carries explicit write semantics:
- `OverwritePartition`: Idempotent partition replacement (`batch_size` must be `>=` and aligned to physical `partition_by` granularity—checked at `plan` time!).
- `UpsertMoW`: Idempotent on Doris `UNIQUE KEY` Merge-on-Write.
- `AppendMerge`: Non-idempotent `INSERT INTO` on Doris `AGGREGATE KEY`; Temporal retries require partition guard or explicit compensation rather than blind retry.
- `RefreshMtmv`: Idempotent partition refresh.
- **Explicit column lists:** `karst` always generates `INSERT INTO/OVERWRITE tbl (col1, col2, ...) SELECT ...` from bound schemas—never positional inserts.

### Cross-Model Physical Checks
- **`colocate_with` validation:** `karst-semantics` verifies at `plan` time that models sharing a `colocate_with` group agree on bucket counts and distribution key types.

---

## 5. Canonical `DataType` & Drift Guard Matrix

| Canonical `DataType` | Doris Internal | Iceberg (via Gravitino) | `karst` Compile-Time & Drift Rule |
| :--- | :--- | :--- | :--- |
| `Boolean` | `BOOLEAN` | `boolean` | Exact match |
| `TinyInt` / `SmallInt` | `TINYINT` / `SMALLINT` | Widens to `int` | Equivalent to `Int` on Iceberg targets (no false schema drift) |
| `Int` / `BigInt` | `INT` / `BIGINT` | `int` / `long` | Exact match |
| `LargeInt` | `LARGEINT` | Unsupported | **Plan error** on `ICEBERG` / `HYBRID_TIERED` (suggest `DECIMAL(38,0)` or `STRING`) |
| `Float` / `Double` | `FLOAT` / `DOUBLE` | `float` / `double` | Exact match |
| `Decimal { precision, scale }` | `DECIMAL(p, s)` (p ≤ 76) | `decimal(p, s)` (p ≤ 38) | **Plan error** if `precision > 38` on `ICEBERG` / `HYBRID_TIERED` |
| `String` / `VarChar(n)` / `Char(n)` | `STRING` / `VARCHAR(n)` / `CHAR(n)` | `string` | Equivalent to `String` on Iceberg targets during drift diffing |
| `Binary` | `VARBINARY` / `STRING` | `binary` | Exact match |
| `Date` | `DATE` | `date` | Exact match |
| `Timestamp { precision, tz }` | `DATETIME(0..=6)` (NTZ) | `timestamp` / `timestamptz` | Iceberg v2 requires `precision == 6` (µs); v3 permits `ns` |
| `Variant` | `VARIANT` | Iceberg v3 `variant` only | **Plan error** on Iceberg `format-version = 2`; allowed on v3 |
| `Json` | `JSON` | `string` / `variant` | Validated per target |
| `Bitmap` / `Hll` / `QuantileState` | Native aggregate types | Unsupported | **Plan error** on `ICEBERG` / `HYBRID_TIERED`; allowed on `DORIS` & `MATERIALIZED_VIEW` |
| `Array` / `Map` / `Struct` | Native | Native | Recursive element/value validation |

---

## 6. Catalog & Virtual Environment Contracts

### 4-Part Identifiers
Every `TableRef` resolves via configured defaults in `karst.toml` to `(metalake?, catalog?, schema?, table)` with explicit case-folding/quoting tracking (`quoted: bool`).

### Gravitino REST + Iceberg REST Catalog Endpoints
`karst-catalog-gravitino` uses 6 endpoints:
1. `GET /api/metalakes/{ml}/catalogs/{cat}` (provider discovery)
2. `GET /api/metalakes/{ml}/catalogs/{cat}/schemas/{sch}/tables` (table listing)
3. `GET /api/metalakes/{ml}/catalogs/{cat}/schemas/{sch}/tables/{tbl}` (schema, partitions, properties)
4. `GET /api/metalakes/{ml}/objects/table/{fullName}/tags` (governance / PII tags)
5. `PUT /api/metalakes/{ml}/catalogs/{cat}/schemas/{sch}/tables/{tbl}` (two-way metadata push-back on promotion)
6. `GET /iceberg/v1/{prefix}/namespaces/{ns}/tables/{tbl}` (Iceberg `current-snapshot-id`, branches/tags, Iceberg field IDs)

### Frozen `CatalogSnapshot` & Multi-Source Offline Contracts
At the start of `plan`, `CatalogProvider` (`GravitinoCatalog`, `DorisCatalog`, or `StaticCatalog`) resolves all referenced external tables into a serializable `CatalogSnapshot`. All downstream binding, `SELECT *` expansion, hashing, and diffing run 100% offline against that frozen snapshot.

`karst catalog-sync` can populate `catalog.toml` from live Gravitino/Doris or offline across:
- `--ddl-dir` (repeatable): Doris 4.x & Iceberg SQL / `atlas-doris` migrations (`${VAR}` interpolated, external Iceberg catalog detection)
- `--atlas-hcl-dir` (repeatable): Pure-Rust Atlas PostgreSQL `schema.hcl` importer (`StorageKind::Jdbc`, array/PG types, tenant schema rewriting)
- `--proto-dir` (repeatable): Pure-Rust Protobuf contract importer parsing `(azra.common.v1.table_meta)` & `(azra.common.v1.column_meta)` with cross-file `inline_nested: true` flattening and scope-aware Doris/Iceberg emission

`karst drift` validates both live/offline Doris physical DDL (`--live-ddl` / `--doris-host`) and schema contract drift (`--proto-dir`, `--atlas-hcl-dir`, `--contract-catalog` against `.ksql` models or `--ddl-dir` migrations with `--strict` and `--json`).

### Pluggable `VirtualEnvStrategy`
- `DorisViewEnv` (v0 default): Physical hashed tables (`mesh__<schema>.<model>__<hash>`) exposed via Doris views (`CREATE OR REPLACE VIEW`). Works uniformly for Doris internal, Iceberg, and `HYBRID_TIERED` (`UNION ALL` with `view_cutoff_ts`).
- `IcebergBranchWapEnv` / `IcebergViewEnv`: Writes dev/PR runs to Iceberg branches, runs audits, and fast-forwards `main` in Gravitino for multi-engine lakehouse visibility.

---

## 7. 3-Way Snapshot Fingerprinting & Safe Hints

| Hash | Inputs | Change Classification |
| :--- | :--- | :--- |
| **`data_hash`** (`SHA-256`) | Normalized query AST + expanded `SELECT *` + upstream `data_hash`es + `HintClass::Semantic` hints + macro/WASM bytes | AST/column diff → **Non-Breaking** (additive) or **Breaking** (new physical table + backfill + view swap) |
| **`physical_hash`** (`SHA-256`) | `storage` spec diffed against live `SHOW CREATE TABLE` / Gravitino metadata | Online-alterable (`PROPERTIES`, inverted index, dynamic partitions, Iceberg field-ID evolution) → `ALTER TABLE`; immutable (Doris key model/columns, `DISTRIBUTED BY`) → **Breaking** |
| **`meta_hash`** (`SHA-256`) | Descriptions, tags, owners, audits, `HintClass::ExecutionOnly` hints, `session` settings | Metadata/view update only; zero data rebuild |

### Safe-by-Default Hint Classification
- `HintClass::ExecutionOnly` (excluded from `data_hash`): `LEADING(...)`, `BROADCAST`, `SHUFFLE`, and allowlisted `SET_VAR` keys (`query_timeout`, `exec_mem_limit`, `parallel_pipeline_task_num`, `cloud_cluster`, `compute_group`, `workload_group`, `enable_profile`).
- `HintClass::Semantic` (included in `data_hash`, **default for unknown `SET_VAR` keys**): e.g. `time_zone`, `sql_mode`, `enable_decimal256`, or unknown `/*+ ... */` hints.

---

## 8. 5-Table `StateStore` (SQLite & Postgres)

Identical schema across local SQLite and production Postgres via `karst-state` (direct `libsqlite3` FFI for SQLite and pure-Rust PostgreSQL Wire Protocol v3.0 over `karst-net` TLS + `SCRAM-SHA-256` auth for Postgres), with idempotent `karst_schema_migrations(version, applied_at)` v2 evolution (`change_category`, `parent_snapshot_id`, `physical_table_override`):

1. `snapshots` — `snapshot_id` (`SHA-256`), `model_name`, `data_hash`, `physical_hash`, `meta_hash`, `storage_kind`, `physical_targets_json` (`[{ tier, storage_kind, table_ref }]`), `schema_json`, `upstream_ids_json`, `created_at`
2. `environments` — `env_name`, `env_epoch` (monotonic fencing), `active_plan_id`, `expires_at`, `updated_at`
3. `environment_bindings` — `(env_name, model_name)` → `snapshot_id`, `virtual_ref`, `view_cutoff_ts`
4. `intervals` — `(snapshot_id, tier, start_ts, end_ts)` half-open UTC epochs coalesced on write, `plan_id`, `filled_at`
5. `plans` — `plan_id`, `env_name`, `base_env_epoch`, `status`, `plan_json` (zero secrets), `catalog_snapshot_json`, `temporal_workflow_id`, `created_at`, `completed_at`

---

## 9. Temporal Orchestration Contract

`engine-core` emits a pure, serializable `ExecutionPlan` DAG executed either locally (`LocalExecutor`) or durably via Temporal:

- **Single-writer per environment:** Deterministic workflow ID `env-apply-<env_name>` (`WorkflowIdConflictPolicy::FAIL`) + optimistic `base_env_epoch == env_epoch` check in `PromoteEnvironment`.
- **Step activities & compute routing:** `PlanStep`s (`CreatePhysicalTable`, `AlterPhysicalTable`, `LoadSeed`, `RunIntervalBatch`, `RunFullRefresh`, `OffloadHotToCold`, `EvictHotPartitions`, `RefreshMaterializedView`, `RunAudit`, `PromoteEnvironment`, `RecordIntervals`, `GcPhysicalTable`) route to per-`compute_group` Temporal Task Queues.
- **Query attribution & clean cancellation:** Queries carry `/* karst: plan=... model=... step=... */` labels. Activities heartbeat every 10s; on Temporal cancellation, the activity sends `KILL QUERY` to Doris FE so zombie queries do not burn compute.
- **Zero secrets in workflow history:** `ExecutionPlan` carries only named connection profile IDs (e.g. `doris_prod`, `gravitino_prod`); workers resolve credentials locally.
- **Pre-promotion audits:** `RunAudit` runs against candidate physical tables *before* `PromoteEnvironment`. Failures leave `prod` untouched.
- **Scheduled GC (`EnvGcWorkflow`):** Expires TTL'd `pr_*`/`dev_*` environments, drops unreferenced `__<hash>` physical tables beyond the rollback retention window, and coordinates Iceberg snapshot expiration so pinned rollback snapshots are never deleted.

---

## 10. Phased Roadmap

1. **Phase 1 — Compiler & Dry-Run Planner:** `karst-syntax` (Doris 4.x + Iceberg + `@macro` lexer/parser/formatter with non-fatal diagnostics), `karst-semantics` (4-part refs, type/drift guards, hint classification, CTE-aware dependencies, lineage), `karst-cli` (`parse`, `fmt`, `deps`, `check`, dry-run `plan`).
2. **Phase 2 — Live Doris + Gravitino Engine:** `karst-catalog-gravitino`, `karst-catalog-doris`, `karst-state` (SQLite/Postgres), `karst-adapter-doris` (MySQL wire, Stream Load, `SHOW ALTER TABLE` polling, `KILL QUERY`), `DorisViewEnv`, `HYBRID_TIERED` + `MTMV`, CTE-injected `karst test`, `LocalExecutor` + Temporal step runner.
3. **Phase 3 — WASM Plugins, Lakehouse Native Envs & Migration Dialects:** `karst-wasm` (pure-Rust WASM 1.0 ABI v1), `IcebergBranchWapEnv` / `IcebergViewEnv`, and composable source dialect rewrite passes (`Spark/Hive/Postgres/Trino/Snowflake/BigQuery/ClickHouse/DuckDB → Doris`) in `karst-dialects`.
4. **Phase 4 — `SCD_TYPE_2` & Watermark Enforcement, Language Server, Lifecycle & Online Operations:** `SCD_TYPE_2` lifecycle rendering, watermark-aware `HYBRID_TIERED` backfill splitting & `EvictHotPartitions`, PostgreSQL Wire `StateStore` (`postgres://`), pure-Rust `karst-lsp` (`diagnostics`, `formatting`, `hover`, `definition`, `completion`, `documentSymbol`, `references`, `prepareRename`/`rename`, `workspaceSymbol`, `codeAction`, `semanticTokens`, `signatureHelp`, `foldingRange`, `inlayHint`, `documentHighlight`, `selectionRange`, `codeLens`, `callHierarchy`, `documentLink`, `linkedEditingRange`), live Doris catalog sync (`karst-adapter-doris`), Gravitino promotion push-back, RFC 4180 CSV seeds (`karst init`), virtual env `envs`/`history`/`rollback`/`expire-env`/`--ttl`, state-aware incremental batching (`batch_size`, `lookback`, `--restate`), `--select` subgraph filtering with epoch-fenced `export-steps`, online `ALTER TABLE` auto-planning & `SHOW ALTER TABLE COLUMN` polling, stateful Temporal `PromoteEnvironment` & Go `ExportStepsActivity`, self-contained Temporal custom audits, `stream-load` CLI, downstream column lineage, standalone `audit`, `diff`, `table-diff`, `docs`, `validate`, `ci-check`, `impact`, `lint`, `stats`, `explain`, `migrate`, `inspect`, directory-aware `fmt`, full multi-dialect suite (`spark`, `hive`, `postgres`, `trino`, `snowflake`, `bigquery`, `clickhouse`, `duckdb`, `mysql`, `redshift`, `tsql`, `oracle`, `databricks`, `sqlite`, `starrocks`), Nix package output, VS Code/Neovim editor integrations, and end-to-end CLI binary test coverage.
5. **Phase 5 — Multi-Tenant Templates, Doris 4.x/Iceberg Parity, Atlas HCL & Protobuf Contract Sync/Drift:** `${VAR}` template interpolation (`karst.toml` `[vars]`, `[environments.<env>.vars]`, `--var KEY=VAL`, `examples/multi_tenant/`, Temporal Go `Vars`), Doris 4.x admin/cluster DDL & user/host specs, Iceberg/rollup SQL parity (`NOT LIKE`/`NOT ILIKE`/`NOT REGEXP`, `CREATE EXTERNAL CATALOG`, `UPDATE`/`DELETE`/`MERGE`), `atlas-doris`/ADR-0008 `lint --doris-policy` (`K007`) & drift checks (`ANN` index, immutable `sequence_col`/`storage_vault_name`/`colocate_with`), `karst-exec` `${VAR}` CTE unit-test & `--live-ddl-dir` support, LSP `${VAR}`/catalog hover & completion, `StorageKind::Jdbc`, unified offline `catalog-sync` across `--ddl-dir`/`--atlas-hcl-dir`/`--proto-dir`, and contract-aware `karst drift` comparing Protobuf/Atlas HCL/`catalog.toml` contracts against `.ksql` models and `--ddl-dir` migrations.
6. **Phase 6 — Production Readiness (`v0.3.0`):** Shared `karst-net` TLS/mTLS (`rustls`) + pure-Rust auth (`SCRAM-SHA-256` for Postgres, MySQL `CLIENT_SSL`/`caching_sha2_password`/JWT + HTTPS/`100-continue`/Bearer Stream Load for Doris, `OAuth2ClientCredentials` for Gravitino/Iceberg REST) and non-secret `[profiles.*]` config (`6A`), bounded-concurrency parallel Temporal DAG scheduling with `KARST_EVENT` connection-ID heartbeats, `KILL QUERY` cancellation, `PlanAndApplyWorkflow` approvals, and `MultiTenantApplyWorkflow` fan-out (`6B`), SQLMesh forward-only plans (`--forward-only`, `--effective-from`, `--dev-preview-intervals`, pre-DML online `ALTER TABLE` ordering, `StateStore` schema v2) + true Iceberg WAP branch isolation and `assert-ref-snapshot-id`/`set-snapshot-ref` promotion (`6C`), live Docker conformance suite (`docker-compose.integration.yml`, `scripts/run-integration-tests.sh`, [docs/INTEGRATION_TESTING.md](INTEGRATION_TESTING.md)) verified against PostgreSQL 16 TLS+SCRAM, Apache Doris 4.0.0 FE+BE, Apache Gravitino 1.0.0, Iceberg REST 1.0.0, and Temporal 1.25 (`6D`), and `wasmi` fuel-metered ABI v1 plugin execution with `.karst-cache/wasm/<sha256>.wasm` and a real `wasm32` Rust sample plugin (`6E`). See [docs/PHASE6_RFC.md](PHASE6_RFC.md).
7. **Phase 7 — Multi-Tenant Bundles, Migration Provenance & Contract Governance (`v0.4.0`):** Stateless `karst compile --bundle --preserve-vars <CSV>` emitting `manifest.json` (`karst.dev/bundle/v1` with topologically sorted `objects[]`, unrendered `sha256`, split MTMV `query_sha256`/`properties_sha256`, `depends_on_tables`, `output_columns[]`, and `retired.toml`) + `NNN_<name>.sql` files; `--migrations-root <dir>` unrendered `${VAR}` DDL replay tracking per-table/per-column migration timestamps to automatically emit `requires_chains`; `karst contract snapshot` / `karst contract check --baseline <lock.json>` breaking-change gate built on `classify_model_diff` + `is_safe_type_widening`; and 4 generic multi-tenant `--doris-policy` lint rules (`K_NO_SCHEDULED_MTMV`, `K_NO_SELECT_STAR`, `K_TENANT_ISOLATION`, `K_NO_NONDETERMINISTIC_MTMV`), keeping domain-specific rules in Phase 6E WASM `lint_plan` plugins. See [docs/PHASE7_RFC.md](PHASE7_RFC.md).
