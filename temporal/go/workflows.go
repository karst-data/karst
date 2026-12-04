package karsttemporal

import (
	"fmt"
	"time"

	"go.temporal.io/sdk/temporal"
	"go.temporal.io/sdk/workflow"
)

// TemporalStepRequest matches the exact JSON contract produced by `karst export-steps`
// and consumed by `karst exec-step --payload`. Payloads carry zero credentials.
type TemporalStepRequest struct {
	PlanID           string  `json:"plan_id"`
	WorkflowID       string  `json:"workflow_id"`
	EnvName          string  `json:"env_name"`
	ExpectedEnvEpoch int64   `json:"expected_env_epoch"`
	StepID           string  `json:"step_id"`
	StepKind         string  `json:"step_kind"`
	Model            string  `json:"model"`
	DorisProfile     *string `json:"doris_profile,omitempty"`
	ComputeGroup     *string `json:"compute_group,omitempty"`
	TaskQueue        string  `json:"task_queue"`
	WriteSemantics   string  `json:"write_semantics"`
	RetrySafe        bool    `json:"retry_safe"`
	SQL              string  `json:"sql"`
	PhysicalTable    *string `json:"physical_table,omitempty"`
	AuditExpr        *string `json:"audit_expr,omitempty"`
	Tier             *string `json:"tier,omitempty"`
	StartTS          *string `json:"start_ts,omitempty"`
	EndTS            *string `json:"end_ts,omitempty"`
	SnapshotID       *string `json:"snapshot_id,omitempty"`
	PlanJSON         *string `json:"plan_json,omitempty"`
}

// EnvApplyInput configures a single-writer environment apply workflow.
// Callers should start this workflow with WorkflowID `env-apply-<Env>` and
// `WorkflowIDConflictPolicy: WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING` (or fail)
// to preserve Karst's single-writer-per-environment guarantee.
// Connection credentials remain strictly on workers rather than workflow history.
type EnvApplyInput struct {
	ProjectDir string                `json:"project_dir,omitempty"`
	Env        string                `json:"env"`
	Vars       map[string]string     `json:"vars,omitempty"`
	WorkflowID string                `json:"workflow_id"`
	StatePath  string                `json:"state_path,omitempty"`
	DryRun     bool                  `json:"dry_run"`
	Steps      []TemporalStepRequest `json:"steps"`
}

// EnvGcInput configures periodic or on-demand garbage collection of expired
// snapshots and retired physical tables.
type EnvGcInput struct {
	Env       string `json:"env"`
	StatePath string `json:"state_path"`
	DryRun    bool   `json:"dry_run"`
}

// EnvApplyWorkflow executes Karst plan steps sequentially in topological order.
// Non-retry-safe steps (such as AppendMerge writes or non-idempotent DDL)
// run with MaximumAttempts = 1 and halt immediately before PromoteEnvironment
// runs if any earlier step fails.
func EnvApplyWorkflow(ctx workflow.Context, input EnvApplyInput) error {
	logger := workflow.GetLogger(ctx)
	logger.Info("starting karst EnvApplyWorkflow", "env", input.Env, "steps", len(input.Steps))

	for i, step := range input.Steps {
		retryPolicy := &temporal.RetryPolicy{
			InitialInterval:    2 * time.Second,
			BackoffCoefficient: 2.0,
			MaximumInterval:    time.Minute,
			MaximumAttempts:    3,
		}
		if !step.RetrySafe {
			retryPolicy.MaximumAttempts = 1
		}

		actOpts := workflow.ActivityOptions{
			StartToCloseTimeout: 30 * time.Minute,
			HeartbeatTimeout:    1 * time.Minute,
			RetryPolicy:         retryPolicy,
		}
		if step.TaskQueue != "" {
			actOpts.TaskQueue = step.TaskQueue
		}
		actCtx := workflow.WithActivityOptions(ctx, actOpts)

		payload := ExecStepInput{
			ProjectDir: input.ProjectDir,
			Env:        input.Env,
			Vars:       input.Vars,
			StatePath:  input.StatePath,
			DryRun:     input.DryRun,
			Step:       step,
			StepIndex:  i,
		}

		var result ExecStepResult
		if err := workflow.ExecuteActivity(actCtx, ExecStepActivity, payload).Get(ctx, &result); err != nil {
			return fmt.Errorf("karst step %d (%s / %s) failed: %w", i, step.StepKind, step.Model, err)
		}
	}

	return nil
}

// EnvGcWorkflow invokes `karst exec-step` with a synthetic GC step so scheduled
// snapshot expiration runs cleanly on the worker fleet.
func EnvGcWorkflow(ctx workflow.Context, input EnvGcInput) error {
	actOpts := workflow.ActivityOptions{
		StartToCloseTimeout: 10 * time.Minute,
		HeartbeatTimeout:    30 * time.Second,
		RetryPolicy: &temporal.RetryPolicy{
			InitialInterval:    2 * time.Second,
			BackoffCoefficient: 2.0,
			MaximumAttempts:    3,
		},
	}
	actCtx := workflow.WithActivityOptions(ctx, actOpts)

	payload := ExecStepInput{
		StatePath: input.StatePath,
		DryRun:    input.DryRun,
		Step: TemporalStepRequest{
			EnvName:   input.Env,
			StepID:    fmt.Sprintf("gc-%s", input.Env),
			StepKind:  "gc_sweep",
			RetrySafe: true,
		},
	}

	var result ExecStepResult
	return workflow.ExecuteActivity(actCtx, ExecStepActivity, payload).Get(ctx, &result)
}
