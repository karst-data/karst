# Karst Phase 6 RFC — Production Readiness

**Status:** Implemented & Live Conformance Verified (`v0.3.0`)  
**Branches:** `feat/phase6a-wire-tls-auth` .. `feat/phase6e-wasmi-and-plugins` -> `fix/phase6-live-conformance` -> `feat/v030-phase6-production-readiness`  
**Target Engines:** Apache Doris 4.x+ (Nereids) & Apache Iceberg (via Apache Gravitino)  
**Orchestration:** Temporal + local `LocalExecutor`

---

## 1. Objective & Dependency Boundary

Phases 1–5 built a complete SQL compiler, multi-dialect transpiler, planner, LSP, and offline contract/drift engine across 11 crates. Phase 6 closes the gap between **offline/mocked correctness** and **production cluster readiness** across five milestones (`6A`–`6E`).

### Selective Dependency Policy
- **Strictly zero `crates.io` dependencies (unchanged):** `karst-syntax`, `karst-semantics`, `karst-dialects`, `karst-core`, `karst-lsp`.
- **Minimal, pure-Rust perimeter crates only** (preserving fast builds, `flake.nix`, and static `musl` releases without OpenSSL/glibc/CMake coupling):
  - **TLS (`karst-net`):** `rustls` (`ring` + `tls12` + `std`, `default-features = false`), `rustls-pemfile`, `rustls-pki-types`, `webpki-roots`.
  - **WASM (`karst-wasm`):** `wasmi` (pure-Rust interpreter with deterministic fuel metering, no Cranelift/JIT binary bloat).
- **Auth algorithms (`SCRAM-SHA-256`, `caching_sha2_password`, JWT/OAuth2):** pure Rust in-tree.

---

## 2. Milestone 6A — Production Wire Transport, TLS & Modern Auth

### Shared `karst-net` Crate
- Unified `StreamTransport` (`Plain(TcpStream) | Tls(Box<StreamOwned<ClientConnection, TcpStream>>)`) implementing `Read + Write + Debug`.
- `TlsMode`: `Disable | Prefer | Require | VerifyCa | VerifyFull`.
- `TlsConfig`: `mode`, optional `ca_cert_path`, `client_cert_path`, `client_key_path` (mTLS), and SNI `server_name`.
- Pure-Rust crypto helpers: `sha256`, `hmac_sha256`, `pbkdf2_hmac_sha256`, `constant_time_eq`, `base64_encode`/`decode`, `random_nonce_base64`.

### Postgres `StateStore` (`karst-state`)
- **TLS:** Parse `?sslmode=...&sslrootcert=...&sslcert=...&sslkey=...&sslservername=...` in `PgConfig::from_url`; send PostgreSQL `SSLRequest` (`80877103`), read `S`/`N`, and upgrade via `rustls` before `StartupMessage`.
- **Auth:** Full RFC 5802 / RFC 7677 **`SCRAM-SHA-256`** (`AuthenticationSASL` → `SASLInitialResponse` → `SASLContinue` → `SASLFinal` server signature verification), keeping MD5/cleartext fallback for local dev.
- **Schema migrations:** Add `karst_schema_migrations(version, applied_at)` across SQLite and Postgres so Phase 6C schema additions migrate existing state stores idempotently.

### Doris FE MySQL & Stream Load (`karst-adapter-doris`)
- **MySQL TLS:** Negotiate `CLIENT_SSL` (`0x0000_0800`) via MySQL `SSLRequest` packet before `HandshakeResponse41`.
- **MySQL Auth:** Add `caching_sha2_password` (fast path `0x01 0x03` + TLS full auth `0x01 0x04`) and `mysql_clear_password` / JWT token pass-through over TLS (`DorisAuthMethod::{Auto, NativePassword, CachingSha2Password, ClearPasswordJwt}`).
- **Framing & session prelude:** Support multi-packet (`>= 16 MiB - 1`) queries/results and optional per-connection session setup (`session_vars`).
- **Stream Load fixes:**
  - Support `https://` for both initial FE request and `307`/`302` BE redirect targets.
  - Fix `Expect: 100-continue` handling: await `100 Continue` (or early `307`/`4xx`/`5xx`) before streaming payload bytes, with short-timeout fallback.
  - Support `Authorization: Bearer <token>` in addition to Basic auth.

### Gravitino & Iceberg REST (`karst-catalog-gravitino`)
- Support `https://` via `StreamTransport` TLS.
- Add `HttpAuth::OAuth2ClientCredentials { token_url, client_id, client_secret, scope }` with in-memory token caching and expiry-aware refresh.

### Non-Secret Profiles & CLI (`karst-core`, `karst-cli`)
- Parse `[profiles.doris.<name>]` and `[profiles.gravitino.<name>]` in `karst.toml` (host, port, user, database, URL, TLS mode, CA cert, auth method) with zero secrets stored in project config or Temporal workflow history; resolve secrets from worker environment variables and CLI flags (`--doris-tls`, `--doris-ca-cert`, `--doris-auth`, `--doris-token`, `--tls-mode`, `--ca-cert`, `--oauth-*`).

---

## 3. Milestone 6B — Parallel Temporal DAG Execution, Cancellation & Workflows

- Serialize `depends_on` and `concurrency_group` in `TemporalStepRequest` (`karst-exec`) and support `--concurrency N` in `LocalExecutor`.
- Upgrade `EnvApplyWorkflow` (`temporal/go/workflows.go`) from sequential execution to a bounded-concurrency DAG scheduler using `workflow.NewSelector`, cancelling in-flight siblings on failure before `PromoteEnvironment`.
- Add live `connection_id` + `query_tag` handshake emission in `karst exec-step` propagated via `ExecStepActivity` heartbeats, wiring `CancelStepActivity` (`KILL QUERY`) on activity/workflow cancellation.
- Add `PlanAndApplyWorkflow` (with optional signal-based prod approval gates) and `MultiTenantApplyWorkflow` (fan-out across `${VAR}` tenant matrices).

---

## 4. Milestone 6C — SQLMesh Semantics: Forward-Only Plans & True Iceberg WAP

- **Forward-Only Plans:** Support `forward_only = true` in `.ksql` headers and `--forward-only` / `--effective-from` / `--dev-preview-intervals` in CLI/planner; classify changes as `Breaking | NonBreaking | ForwardOnly | MetadataOnly`, reject immutable Doris physical changes under forward-only, reuse active physical table FQNs, carry forward prior filled intervals, and propagate indirect non-breaking changes cleanly.
- **StateStore Schema v2:** Add `change_category`, `parent_snapshot_id`, and `physical_table_override`.
- **True `IcebergBranchWapEnv`:** Isolate interval/refresh writes on `wap_<env>` branches, audit `<tbl>@branch(wap_<env>)`, and promote `prod` via atomic `FAST FORWARD` / Iceberg REST `assert-ref-snapshot-id` + `set-snapshot-ref` with rollback epoch tags.

---

## 5. Milestone 6D — Live Doris 4.x + Gravitino + Postgres + Temporal Conformance Suite

- Add `docker-compose.integration.yml` running Apache Doris 4.x FE+BE, Apache Gravitino + Iceberg REST, PostgreSQL 16 (`scram-sha-256` + TLS), and Temporal server + Go worker.
- Add `#[ignore]` integration tests covering SCRAM+TLS fencing, Doris `SHOW CREATE TABLE` round-trip drift, `SHOW ALTER TABLE COLUMN` polling, MTMV partition refreshes, Stream Load `100-continue` + `307`, `HYBRID_TIERED` watermark eviction, and parallel Temporal DAG + `KILL QUERY`.

---

## 6. Milestone 6E — Real-World WASM Runtime (`karst-wasm`)

- Replace the hand-rolled `I32`/`I64`-only stack interpreter in `karst-wasm` with `wasmi`, preserving the `abi_version = 1` contract (`eval_macro`, `generate_models`, `lint_plan`) and deterministic fuel metering.
- Add a real `wasm32-unknown-unknown` Rust plugin under `examples/plugins/` and `.karst-cache/wasm/<sha256>.wasm` caching.
