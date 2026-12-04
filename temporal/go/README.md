# Karst Temporal Go Worker Template

Reference Temporal Go SDK orchestration package wrapping Karst's deterministic plan export (`karst export-steps`), zero-secret step runner (`karst exec-step`), and query cancellation (`karst cancel-step`).

## Structure

- `workflows.go` — `EnvApplyWorkflow` (executes `TemporalStepRequest` steps sequentially, honors per-step `TaskQueue` routing, sets `MaximumAttempts = 1` when `!RetrySafe`, and halts before promotion on error) and `EnvGcWorkflow` (dispatches a `gc_sweep` step).
- `activities.go` — `ExecStepActivity` (writes `TemporalStepRequest` JSON payloads to a temp file, emits heartbeats every 15s, and invokes `karst exec-step --payload`) and `CancelStepActivity` (invokes `karst cancel-step --connection-id <id>` to issue Doris `KILL QUERY`).
- `worker.go` — `RunWorker` (`TEMPORAL_ADDRESS`, `TEMPORAL_NAMESPACE`, `KARST_TASK_QUEUE`, defaulting to `karst-env-apply`).

## Zero-Secret Payloads & Worker Env Vars

Workflow histories carry zero database credentials. State stores can be local SQLite paths or `postgres://` / `postgresql://` URLs via `StatePath` (`--state`). When `DryRun` is `false`, `ExecStepActivity` and `CancelStepActivity` read Apache Doris connection settings strictly from worker environment variables and pass them via CLI flags:

- `KARST_DORIS_HOST` -> `--doris-host`
- `KARST_DORIS_PORT` -> `--doris-port`
- `KARST_DORIS_USER` -> `--doris-user`
- `KARST_DORIS_PASSWORD` -> `--doris-password`
- `KARST_DORIS_DB` -> `--doris-db`

## Usage

1. Export steps from your Karst project:
   ```sh
   karst export-steps examples/lakehouse --env prod --workflow-id env-apply-prod > steps.json
   ```
   For multi-tenant templated projects (`examples/multi_tenant`), populate `Vars` (and optionally `ProjectDir`) on `EnvApplyInput`, `ExportStepsInput`, or `ExecStepInput` to forward sorted `--var KEY=VAL` overrides cleanly to every `export-steps` and `exec-step` invocation.
2. Start a worker (`KARST_BIN` overrides the `karst` executable path on `$PATH`), ensuring callers start workflows with ID `env-apply-<env>` for single-writer serialization per environment.
