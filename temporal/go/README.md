# Karst Temporal Go Worker Template

Reference Temporal Go SDK orchestration package wrapping Karst's deterministic plan export (`karst export-steps`) and zero-secret step runner (`karst exec-step`).

## Structure

- `workflows.go` — `EnvApplyWorkflow` (executes `TemporalStepRequest` steps sequentially, honors per-step `TaskQueue` routing, sets `MaximumAttempts = 1` when `!RetrySafe`, and halts before promotion on error) and `EnvGcWorkflow`.
- `activities.go` — `ExecStepActivity` (writes `TemporalStepRequest` JSON payloads to a temp file, emits heartbeats every 15s, and invokes `karst exec-step --payload`).
- `worker.go` — `RunWorker` (`TEMPORAL_ADDRESS`, `TEMPORAL_NAMESPACE`, `KARST_TASK_QUEUE`, defaulting to `karst-env-apply`).

## Zero-Secret Payloads & Worker Env Vars

Workflow histories carry zero database credentials. When `DryRun` is `false`, `ExecStepActivity` reads Apache Doris connection settings strictly from worker environment variables and passes them via CLI flags:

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
2. Start a worker (`KARST_BIN` overrides the `karst` executable path on `$PATH`), ensuring callers start workflows with ID `env-apply-<env>` for single-writer serialization per environment.
