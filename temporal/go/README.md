# Karst Temporal Go Worker Template

Reference Temporal Go SDK orchestration package wrapping Karst's deterministic plan export (`karst export-steps`), zero-secret step runner (`karst exec-step`), and query cancellation (`karst cancel-step`).

## Structure

- `workflows.go` —
  - `EnvApplyWorkflow`: bounded-concurrency DAG scheduler (`MaxParallelSteps`, `MaxPerGroup`) honoring `DependsOn` and per-step `TaskQueue`/`ConcurrencyGroup` routing, setting `MaximumAttempts = 1` when `!RetrySafe`, cancelling in-flight siblings on failure, and halting before `PromoteEnvironment`.
  - `PlanAndApplyWorkflow`: dynamically exports steps via `ExportStepsActivity`, optionally awaits a `karst-plan-approval` signal (`RequireApproval`), and executes `EnvApplyWorkflow` as a child workflow.
  - `MultiTenantApplyWorkflow`: fans out `PlanAndApplyWorkflow` across a `${VAR}` tenant matrix with bounded `MaxConcurrentTenants` and `ContinueOnError` / fail-fast control.
  - `EnvGcWorkflow`: dispatches a `gc_sweep` step.
- `activities.go` — `ExecStepActivity` (writes `TemporalStepRequest` JSON payloads to a temp file, streams `KARST_EVENT` connection-ID/query-tag heartbeats, invokes `karst exec-step --payload --emit-events`, and executes `karst cancel-step` on cancellation), `CancelStepActivity` (invokes `karst cancel-step --connection-id` or `--query-tag` to issue Doris `KILL QUERY`), and `ExportStepsActivity`.
- `worker.go` — `RunWorker` (`TEMPORAL_ADDRESS`, `TEMPORAL_NAMESPACE`, `KARST_TASK_QUEUE`, defaulting to `karst-env-apply`).

## Zero-Secret Payloads & Worker Env Vars

Workflow histories carry zero database credentials. State stores can be local SQLite paths or `postgres://` / `postgresql://` URLs via `StatePath` (`--state`). When `DryRun` is `false`, `ExecStepActivity` and `CancelStepActivity` read Apache Doris connection settings strictly from worker environment variables and pass them via CLI flags:

- `KARST_DORIS_HOST` -> `--doris-host`
- `KARST_DORIS_PORT` -> `--doris-port`
- `KARST_DORIS_USER` -> `--doris-user`
- `KARST_DORIS_PASSWORD` -> `--doris-password`
- `KARST_DORIS_DB` -> `--doris-db`
- `KARST_DORIS_TLS` -> `--doris-tls` (`disable|prefer|require|verify-ca|verify-full`)
- `KARST_DORIS_CA_CERT` -> `--doris-ca-cert`
- `KARST_DORIS_AUTH` -> `--doris-auth` (`auto|native|sha2|jwt`)
- `KARST_DORIS_TOKEN` -> `--doris-token`

## Usage

1. Export steps from your Karst project:
   ```sh
   karst export-steps examples/lakehouse --env prod --workflow-id env-apply-prod > steps.json
   ```
   For multi-tenant templated projects (`examples/multi_tenant`), populate `Vars` (and optionally `ProjectDir`) on `EnvApplyInput`, `ExportStepsInput`, `ExecStepInput`, or `MultiTenantApplyInput` to forward sorted `--var KEY=VAL` overrides cleanly to every `export-steps` and `exec-step` invocation.
2. Start a worker (`KARST_BIN` overrides the `karst` executable path on `$PATH`), ensuring callers start workflows with ID `env-apply-<env>` for single-writer serialization per environment.
3. Run Go unit tests:
   ```sh
   cd temporal/go && go test -v ./...
   ```
