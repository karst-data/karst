package karsttemporal

import (
	"fmt"
	"sort"
	"strings"
	"time"

	"go.temporal.io/sdk/temporal"
	"go.temporal.io/sdk/workflow"
)

// ApprovalSignalName is the Temporal signal used to approve or reject a pending
// PlanAndApplyWorkflow before EnvApplyWorkflow starts.
const ApprovalSignalName = "karst-plan-approval"

// TemporalStepRequest matches the exact JSON contract produced by `karst export-steps`
// and consumed by `karst exec-step --payload`. Payloads carry zero credentials.
type TemporalStepRequest struct {
	PlanID           string   `json:"plan_id"`
	WorkflowID       string   `json:"workflow_id"`
	EnvName          string   `json:"env_name"`
	ExpectedEnvEpoch int64    `json:"expected_env_epoch"`
	StepID           string   `json:"step_id"`
	StepKind         string   `json:"step_kind"`
	Model            string   `json:"model"`
	DorisProfile     *string  `json:"doris_profile,omitempty"`
	ComputeGroup     *string  `json:"compute_group,omitempty"`
	ConcurrencyGroup *string  `json:"concurrency_group,omitempty"`
	TaskQueue        string   `json:"task_queue"`
	DependsOn        []string `json:"depends_on,omitempty"`
	WriteSemantics   string   `json:"write_semantics"`
	RetrySafe        bool     `json:"retry_safe"`
	SQL              string   `json:"sql"`
	PhysicalTable    *string  `json:"physical_table,omitempty"`
	AuditExpr        *string  `json:"audit_expr,omitempty"`
	Tier             *string  `json:"tier,omitempty"`
	StartTS          *string  `json:"start_ts,omitempty"`
	EndTS            *string  `json:"end_ts,omitempty"`
	SnapshotID       *string  `json:"snapshot_id,omitempty"`
	PlanJSON         *string  `json:"plan_json,omitempty"`
}

// StepHeartbeat carries live Doris connection metadata recorded during ExecStepActivity
// so mid-flight cancellations can kill the underlying query cleanly.
type StepHeartbeat struct {
	StepID       string `json:"step_id"`
	ConnectionID uint32 `json:"connection_id,omitempty"`
	QueryTag     string `json:"query_tag,omitempty"`
}

// EnvApplyInput configures a single-writer environment apply workflow.
// Callers should start this workflow with WorkflowID `env-apply-<Env>` and
// `WorkflowIDConflictPolicy: WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING` (or fail)
// to preserve Karst's single-writer-per-environment guarantee.
// Connection credentials remain strictly on workers rather than workflow history.
type EnvApplyInput struct {
	ProjectDir       string                `json:"project_dir,omitempty"`
	Env              string                `json:"env"`
	Vars             map[string]string     `json:"vars,omitempty"`
	WorkflowID       string                `json:"workflow_id"`
	StatePath        string                `json:"state_path,omitempty"`
	DryRun           bool                  `json:"dry_run"`
	MaxParallelSteps int                   `json:"max_parallel_steps,omitempty"`
	MaxPerGroup      int                   `json:"max_per_group,omitempty"`
	Steps            []TemporalStepRequest `json:"steps"`
}

// EnvGcInput configures periodic or on-demand garbage collection of expired
// snapshots and retired physical tables.
type EnvGcInput struct {
	Env       string `json:"env"`
	StatePath string `json:"state_path"`
	DryRun    bool   `json:"dry_run"`
}

// ApprovalDecision is sent via ApprovalSignalName when RequireApproval is enabled.
type ApprovalDecision struct {
	Approved bool   `json:"approved"`
	Approver string `json:"approver,omitempty"`
	Reason   string `json:"reason,omitempty"`
}

// PlanAndApplyInput exports plan steps dynamically, optionally awaits human approval,
// and executes EnvApplyWorkflow as a child workflow.
type PlanAndApplyInput struct {
	Export             ExportStepsInput `json:"export"`
	DryRun             bool             `json:"dry_run"`
	MaxParallelSteps   int              `json:"max_parallel_steps,omitempty"`
	MaxPerGroup        int              `json:"max_per_group,omitempty"`
	RequireApproval    bool             `json:"require_approval,omitempty"`
	ApprovalTimeout    time.Duration    `json:"approval_timeout,omitempty"`
	EnvApplyWorkflowID string           `json:"env_apply_workflow_id,omitempty"`
}

// TenantApplyTarget specifies one tenant/environment slice for MultiTenantApplyWorkflow.
type TenantApplyTarget struct {
	TenantID string            `json:"tenant_id"`
	Env      string            `json:"env"`
	Vars     map[string]string `json:"vars,omitempty"`
}

// MultiTenantApplyInput fans out PlanAndApplyWorkflow across multiple tenants.
type MultiTenantApplyInput struct {
	ProjectDir           string              `json:"project_dir"`
	StatePath            string              `json:"state_path,omitempty"`
	DryRun               bool                `json:"dry_run"`
	MaxConcurrentTenants int                 `json:"max_concurrent_tenants,omitempty"`
	MaxParallelSteps     int                 `json:"max_parallel_steps,omitempty"`
	MaxPerGroup          int                 `json:"max_per_group,omitempty"`
	ContinueOnError      bool                `json:"continue_on_error,omitempty"`
	RequireApproval      bool                `json:"require_approval,omitempty"`
	Tenants              []TenantApplyTarget `json:"tenants"`
}

// MultiTenantApplyResult summarizes per-tenant outcomes for MultiTenantApplyWorkflow.
type MultiTenantApplyResult struct {
	Succeeded []string          `json:"succeeded"`
	Failed    map[string]string `json:"failed,omitempty"`
}

func stepConcurrencyKey(step TemporalStepRequest) string {
	if step.ConcurrencyGroup != nil && strings.TrimSpace(*step.ConcurrencyGroup) != "" {
		return strings.TrimSpace(*step.ConcurrencyGroup)
	}
	if step.ComputeGroup != nil && strings.TrimSpace(*step.ComputeGroup) != "" {
		return strings.TrimSpace(*step.ComputeGroup)
	}
	return ""
}

func validateStepDAG(steps []TemporalStepRequest) error {
	known := make(map[string]bool, len(steps))
	for _, s := range steps {
		if s.StepID == "" {
			return fmt.Errorf("karst step missing step_id")
		}
		if known[s.StepID] {
			return fmt.Errorf("duplicate step_id %q in EnvApplyInput", s.StepID)
		}
		known[s.StepID] = true
	}
	for _, s := range steps {
		for _, dep := range s.DependsOn {
			if !known[dep] {
				return fmt.Errorf("step %q references unknown dependency %q", s.StepID, dep)
			}
		}
	}
	return nil
}

// EnvApplyWorkflow executes Karst plan steps as a bounded-concurrency DAG respecting
// `DependsOn` and optional `ConcurrencyGroup`/`ComputeGroup` limits.
// Non-retry-safe steps (such as AppendMerge writes) run with MaximumAttempts = 1.
// On any step failure, in-flight sibling activities are cancelled (triggering Doris
// `KILL QUERY` inside ExecStepActivity) and the workflow halts before PromoteEnvironment.
func EnvApplyWorkflow(ctx workflow.Context, input EnvApplyInput) error {
	logger := workflow.GetLogger(ctx)
	logger.Info("starting karst EnvApplyWorkflow", "env", input.Env, "steps", len(input.Steps))

	if len(input.Steps) == 0 {
		return nil
	}
	if err := validateStepDAG(input.Steps); err != nil {
		return err
	}

	maxParallel := input.MaxParallelSteps
	if maxParallel <= 0 {
		maxParallel = 4
	}
	maxPerGroup := input.MaxPerGroup
	if maxPerGroup <= 0 {
		maxPerGroup = 2
	}

	childCtx, cancelSiblings := workflow.WithCancel(ctx)
	defer cancelSiblings()
	selector := workflow.NewSelector(ctx)

	completed := make(map[string]bool, len(input.Steps))
	launched := make(map[string]bool, len(input.Steps))
	groupInFlight := make(map[string]int)
	inFlightCount := 0
	var firstErr error

	for len(completed) < len(input.Steps) && firstErr == nil {
		dispatched := false
		for i, step := range input.Steps {
			if inFlightCount >= maxParallel {
				break
			}
			if launched[step.StepID] {
				continue
			}
			ready := true
			for _, dep := range step.DependsOn {
				if !completed[dep] {
					ready = false
					break
				}
			}
			if !ready {
				continue
			}
			groupKey := stepConcurrencyKey(step)
			if groupKey != "" && groupInFlight[groupKey] >= maxPerGroup {
				continue
			}

			launched[step.StepID] = true
			inFlightCount++
			if groupKey != "" {
				groupInFlight[groupKey]++
			}
			dispatched = true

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
			actCtx := workflow.WithActivityOptions(childCtx, actOpts)

			payload := ExecStepInput{
				ProjectDir: input.ProjectDir,
				Env:        input.Env,
				Vars:       input.Vars,
				StatePath:  input.StatePath,
				DryRun:     input.DryRun,
				Step:       step,
				StepIndex:  i,
			}

			stepCopy := step
			idxCopy := i
			keyCopy := groupKey
			fut := workflow.ExecuteActivity(actCtx, ExecStepActivity, payload)
			selector.AddFuture(fut, func(f workflow.Future) {
				inFlightCount--
				if keyCopy != "" {
					groupInFlight[keyCopy]--
				}
				var res ExecStepResult
				if err := f.Get(ctx, &res); err != nil {
					if firstErr == nil {
						firstErr = fmt.Errorf("karst step %d (%s / %s) failed: %w", idxCopy, stepCopy.StepKind, stepCopy.Model, err)
						cancelSiblings()
					}
					return
				}
				completed[stepCopy.StepID] = true
			})
		}

		if inFlightCount == 0 && len(completed) < len(input.Steps) {
			if !dispatched {
				return fmt.Errorf("execution plan DAG deadlock or cycle: %d/%d steps completed", len(completed), len(input.Steps))
			}
		}

		if inFlightCount > 0 {
			selector.Select(ctx)
		}
	}

	// Drain any remaining in-flight sibling activities so cancellation/KILL QUERY finishes cleanly.
	for inFlightCount > 0 {
		selector.Select(ctx)
	}

	return firstErr
}

// PlanAndApplyWorkflow compiles steps dynamically via ExportStepsActivity, optionally
// awaits a human approval signal (`karst-plan-approval`), and invokes EnvApplyWorkflow.
func PlanAndApplyWorkflow(ctx workflow.Context, input PlanAndApplyInput) error {
	actOpts := workflow.ActivityOptions{
		StartToCloseTimeout: 5 * time.Minute,
		RetryPolicy: &temporal.RetryPolicy{
			InitialInterval:    2 * time.Second,
			BackoffCoefficient: 2.0,
			MaximumAttempts:    3,
		},
	}
	actCtx := workflow.WithActivityOptions(ctx, actOpts)

	var steps []TemporalStepRequest
	if err := workflow.ExecuteActivity(actCtx, ExportStepsActivity, input.Export).Get(ctx, &steps); err != nil {
		return fmt.Errorf("export steps: %w", err)
	}
	if len(steps) == 0 {
		return nil
	}

	if input.RequireApproval {
		timeout := input.ApprovalTimeout
		if timeout <= 0 {
			timeout = 24 * time.Hour
		}
		sigCh := workflow.GetSignalChannel(ctx, ApprovalSignalName)
		timerCtx, cancelTimer := workflow.WithCancel(ctx)
		timerFut := workflow.NewTimer(timerCtx, timeout)
		defer cancelTimer()

		var decision ApprovalDecision
		var approvedErr error
		decided := false

		sel := workflow.NewSelector(ctx)
		sel.AddReceive(sigCh, func(c workflow.ReceiveChannel, _ bool) {
			c.Receive(ctx, &decision)
			cancelTimer()
			decided = true
			if !decision.Approved {
				approvedErr = fmt.Errorf("plan rejected by %q: %s", decision.Approver, decision.Reason)
			}
		})
		sel.AddFuture(timerFut, func(f workflow.Future) {
			if !decided {
				decided = true
				approvedErr = fmt.Errorf("plan approval timed out after %s", timeout)
			}
		})
		for !decided {
			sel.Select(ctx)
		}
		if approvedErr != nil {
			return approvedErr
		}
	}

	wfID := input.EnvApplyWorkflowID
	if wfID == "" {
		wfID = input.Export.WorkflowID
	}
	if wfID == "" {
		wfID = fmt.Sprintf("env-apply-%s", input.Export.Env)
	}

	childOpts := workflow.ChildWorkflowOptions{
		WorkflowID: wfID,
	}
	childCtx := workflow.WithChildOptions(ctx, childOpts)
	applyInput := EnvApplyInput{
		ProjectDir:       input.Export.ProjectDir,
		Env:              input.Export.Env,
		Vars:             input.Export.Vars,
		WorkflowID:       wfID,
		StatePath:        input.Export.StatePath,
		DryRun:           input.DryRun,
		MaxParallelSteps: input.MaxParallelSteps,
		MaxPerGroup:      input.MaxPerGroup,
		Steps:            steps,
	}
	return workflow.ExecuteChildWorkflow(childCtx, EnvApplyWorkflow, applyInput).Get(ctx, nil)
}

// MultiTenantApplyWorkflow fans out PlanAndApplyWorkflow across tenant var matrices
// with bounded concurrency and fail-fast or continue-on-error semantics.
func MultiTenantApplyWorkflow(ctx workflow.Context, input MultiTenantApplyInput) (MultiTenantApplyResult, error) {
	result := MultiTenantApplyResult{
		Failed: make(map[string]string),
	}
	if len(input.Tenants) == 0 {
		return result, nil
	}

	maxConcurrent := input.MaxConcurrentTenants
	if maxConcurrent <= 0 {
		maxConcurrent = 4
	}

	childBaseCtx, cancelChildren := workflow.WithCancel(ctx)
	defer cancelChildren()
	selector := workflow.NewSelector(ctx)

	nextIdx := 0
	inFlight := 0
	stopDispatch := false

	for nextIdx < len(input.Tenants) || inFlight > 0 {
		for !stopDispatch && nextIdx < len(input.Tenants) && inFlight < maxConcurrent {
			target := input.Tenants[nextIdx]
			nextIdx++
			inFlight++

			planWFID := fmt.Sprintf("plan-apply-%s-%s", target.TenantID, target.Env)
			applyWFID := fmt.Sprintf("env-apply-%s-%s", target.TenantID, target.Env)
			childCtx := workflow.WithChildOptions(childBaseCtx, workflow.ChildWorkflowOptions{
				WorkflowID: planWFID,
			})
			childInput := PlanAndApplyInput{
				Export: ExportStepsInput{
					ProjectDir: input.ProjectDir,
					Env:        target.Env,
					Vars:       target.Vars,
					StatePath:  input.StatePath,
					WorkflowID: applyWFID,
				},
				DryRun:             input.DryRun,
				MaxParallelSteps:   input.MaxParallelSteps,
				MaxPerGroup:        input.MaxPerGroup,
				RequireApproval:    input.RequireApproval,
				EnvApplyWorkflowID: applyWFID,
			}

			tCopy := target
			fut := workflow.ExecuteChildWorkflow(childCtx, PlanAndApplyWorkflow, childInput)
			selector.AddFuture(fut, func(f workflow.Future) {
				inFlight--
				if err := f.Get(ctx, nil); err != nil {
					result.Failed[tCopy.TenantID] = err.Error()
					if !input.ContinueOnError {
						stopDispatch = true
						cancelChildren()
					}
					return
				}
				result.Succeeded = append(result.Succeeded, tCopy.TenantID)
			})
		}

		if inFlight > 0 {
			selector.Select(ctx)
		} else if stopDispatch {
			break
		}
	}

	sort.Strings(result.Succeeded)
	if len(result.Failed) > 0 {
		return result, fmt.Errorf("%d of %d tenant applies failed", len(result.Failed), len(input.Tenants))
	}
	return result, nil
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
