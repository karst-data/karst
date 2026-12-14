# Karst Phase 7 RFC — Multi-Tenant Bundles, Migration Provenance & Contract Governance

**Status:** Draft -> Implementing (`v0.4.0`)  
**Branch:** `feat/phase7-bundles-contracts-policy`  
**Target Engines:** Apache Doris 4.x+ (Nereids) & Apache Iceberg (via Apache Gravitino)

---

## 1. Objective & Scope Boundary

Phases 1–6 built Karst's pure-Rust compiler, multi-dialect transpiler, semantic binder/differ, `wasmi` ABI v1 plugin runtime, and stateful Temporal execution engine. Phase 7 adds three stateless, multi-tenant authoring and governance capabilities so external tenant orchestrators (such as platform workers holding narrowed per-tenant tokens) can consume deterministic, unrendered SQL view bundles without coupling to `karst-state` or leaking domain-specific policy rules into upstream Karst.

### Zero-Dependency & Policy Boundary
- **Strictly zero `crates.io` dependencies (unchanged):** `karst-syntax`, `karst-semantics`, `karst-dialects`, `karst-core`, `karst-lsp`.
- **Generic core vs. domain plugins:** Core `--doris-policy` lint rules enforce generic Apache Doris 4.x / multi-tenant invariants only (`K_NO_SCHEDULED_MTMV`, `K_NO_SELECT_STAR`, `K_TENANT_ISOLATION`, `K_NO_NONDETERMINISTIC_MTMV`). Organization- or healthcare-specific compliance rules (for example, 42 CFR Part 2 consent filtering) remain out of core Karst and ship as Phase 6E WASM `lint_plan` plugins.

---

## 2. Feature 1 — Stateless Multi-Tenant Bundle Compiler (`karst compile --bundle`)

```bash
karst compile <project_dir> --bundle \
  --preserve-vars TENANT_SLUG,TENANT_BUCKETS \
  [--migrations-root <dir>]... \
  [--ddl-dir <dir_or_file>]... \
  [--iceberg-catalog <name>]... \
  [--retired <retired.toml>] \
  [--out <bundle_dir>] [--json]
```

### Key Mechanics
- **Stateless:** Requires no `StateStore` (SQLite/Postgres) and no live Doris/Gravitino connection.
- **Template variable preservation:** Keys listed in `--preserve-vars` (or `[bundle].preserve_vars` in `karst.toml`) are withheld from `${VAR}` substitution across config defaults, `catalog.toml`, models, macros, and DDL inputs. `CanonicalTableRef::resolve` lowercases identifiers while preserving exact variable casing inside `${...}` placeholders (e.g., `internal.tenant_${TENANT_SLUG}.patients`).
- **Dialect normalization & formatting:** Expands Tier-1 SQL macros and applies Doris 4.x dialect rewrites (including ANSI `agg(...) FILTER (WHERE ...)` -> `CASE WHEN ...`) before emitting deterministic `NNN_<name>.sql` files in DAG topological order.
- **`manifest.json` (`api_version = "karst.dev/bundle/v1"`):**
  - Top-level metadata: `api_version`, `bundle`, `tier`, `plane`, `karst_version`, `digest` (`sha256:<hex>`), `requires_chains` (`{ chain -> version }`), `objects[]`, and `retired[]`.
  - Per-object fields: `name`, `fqn`, `kind` (`view | mtmv | table | external`), `catalog`, `schema`, `owner`, `tier`, `lifecycle`, `contract`, `sql_file`, `sha256` (over unrendered SQL), `depends_on_tables`, `depends_on_objects`, and `output_columns[]` (`name`, `type`, `nullable`) inferred by `karst-semantics::bind_query`.
  - Split MTMV hashes: `query_sha256` (normalized query AST + immutable layout such as `partition_by`, `distributed_by`, `colocate_with`, `storage_vault_name`) and `properties_sha256` (alterable `PROPERTIES` + `REFRESH` clause) plus `mtmv_properties` (`refresh_mode`, `refresh_tier`, `colocate_with`, `allow_mtmv_rebuild`), letting appliers distinguish `ALTER MATERIALIZED VIEW ... SET (...)` from full MTMV replacement.
  - Explicit removals: `retired.toml` (`[[retired]]` entries) emits `retired[]` so missing files are never silently dropped.

---

## 3. Feature 2 — Automatic Migration Provenance (`--migrations-root`)

Passing `--migrations-root <dir>` (repeatable) replays every `<chain>/` (or `<chain>/migrations/`) directory in lexical file order using `karst-adapter-doris`'s unrendered `${VAR}`-aware DDL replayer:

- `CREATE TABLE` records `table_version = <migration_version>` and sets every initial column's version to `<migration_version>`.
- `DROP TABLE` clears prior provenance for that table so recreated tables track from the recreation version.
- `ALTER TABLE ADD COLUMN` / `ADD COLUMNS` / `MODIFY COLUMN` updates that column's version timestamp; `RENAME COLUMN` moves provenance to the new column name; `DROP COLUMN` removes it.
- During `compile --bundle`, Karst walks every model's expanded query AST across **all** clauses (`SELECT`, `FROM`/`JOIN ... ON`, `WHERE`, `GROUP BY`, `HAVING`, `QUALIFY`, `ORDER BY`, `LIMIT`, `OFFSET`, CTEs, subqueries, `CASE`, `FILTER`, window specs, and `SELECT *`) plus transitive `BoundColumn.origins` to compute `max(table_version, referenced_column_versions)` per upstream chain and emit `requires_chains` automatically with zero manual version pinning.

---

## 4. Feature 3 — View Contract Gate & Multi-Tenant `--doris-policy` Lint Rules

### `karst contract snapshot` & `karst contract check`
```bash
karst contract snapshot <project_dir_or_manifest> [--out contracts/output_schema.lock.json]
karst contract check <project_dir_or_manifest> --baseline contracts/output_schema.lock.json [--tier app] [--strict] [--json]
```
- Built directly on `karst-semantics::classify_model_diff` and `is_safe_type_widening`.
- **Allowed (non-breaking):** adding a new object, adding a nullable column, safe type widening (`INT -> BIGINT`, `FLOAT -> DOUBLE`, `VARCHAR(32) -> VARCHAR(64) -> STRING`, `DECIMAL(p1, s1) -> DECIMAL(p2, s2)` with `s2 >= s1` and `p2 - s2 >= p1 - s1`, `DATETIME(0) -> DATETIME(6)`), tightening nullability (`nullable -> NOT NULL`), or removing an object already marked `lifecycle = "deprecated"` in the baseline.
- **Blocked (exit 1 on `contract = "strict"` objects, or all objects under `--strict`):** removing an active object, removing or renaming an output column, narrowing or changing a column to an incompatible type, or widening nullability (`NOT NULL -> nullable`).

### 4 Generic Multi-Tenant `--doris-policy` Rules
| Rule | Severity | Enforces |
| :--- | :--- | :--- |
| **`K_NO_SCHEDULED_MTMV`** | `error` | Rejects `REFRESH ... ON SCHEDULE EVERY ...` on MTMVs (`CREATE MATERIALIZED VIEW` or `MODEL kind MATERIALIZED_VIEW`), preventing N-tenant scheduled refresh storms. |
| **`K_NO_SELECT_STAR`** | `error` | Rejects top-level `SELECT *` / `alias.*` projections in views, models, and queries to prevent silent output schema drift. |
| **`K_TENANT_ISOLATION`** | `error` | When `--tenant-schema-pattern` / `[lint]` is configured or a `${VAR}` tenant schema is auto-detected, rejects unqualified table refs and refs outside the tenant schema or `--allowed-global-schemas`. |
| **`K_NO_NONDETERMINISTIC_MTMV`** | `error` | Rejects non-deterministic functions (`NOW()`, `CURDATE()`, `CURRENT_TIMESTAMP`, `RAND()`, `UUID()`, `UNIX_TIMESTAMP()`, etc.) anywhere inside MTMV queries. |
