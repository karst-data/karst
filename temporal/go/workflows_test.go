package karsttemporal

import (
	"context"
	"errors"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/stretchr/testify/mock"
	"go.temporal.io/sdk/testsuite"
)

func TestEnvApplyWorkflowParallelDAGRespectsDepsAndConcurrency(t *testing.T) {
	var suite testsuite.WorkflowTestSuite
	env := suite.NewTestWorkflowEnvironment()

	var mu sync.Mutex
	var executed []string
	inFlight := 0
	maxSeen := 0

	env.OnActivity(ExecStepActivity, mockAnything(), mockAnything()).Return(
		func(ctx context.Context, input ExecStepInput) (ExecStepResult, error) {
			mu.Lock()
			inFlight++
			if inFlight > maxSeen {
				maxSeen = inFlight
			}
			mu.Unlock()

			time.Sleep(15 * time.Millisecond)

			mu.Lock()
			inFlight--
			executed = append(executed, input.Step.StepID)
			mu.Unlock()
			return ExecStepResult{StepID: input.Step.StepID, Stdout: "ok"}, nil
		},
	)

	steps := []TemporalStepRequest{
		{StepID: "create_a", StepKind: "CreatePhysicalTable", Model: "a", RetrySafe: true},
		{StepID: "create_b", StepKind: "CreatePhysicalTable", Model: "b", RetrySafe: true},
		{StepID: "create_c", StepKind: "CreatePhysicalTable", Model: "c", RetrySafe: true},
		{
			StepID:    "run_d",
			StepKind:  "RunFullRefresh",
			Model:     "d",
			DependsOn: []string{"create_a", "create_b", "create_c"},
			RetrySafe: true,
		},
		{
			StepID:    "promote",
			StepKind:  "PromoteEnvironment",
			Model:     "prod",
			DependsOn: []string{"run_d"},
			RetrySafe: true,
		},
	}

	env.ExecuteWorkflow(EnvApplyWorkflow, EnvApplyInput{
		Env:              "prod",
		WorkflowID:       "env-apply-prod",
		DryRun:           true,
		MaxParallelSteps: 2,
		Steps:            steps,
	})

	if !env.IsWorkflowCompleted() {
		t.Fatal("expected workflow to complete")
	}
	if err := env.GetWorkflowError(); err != nil {
		t.Fatalf("unexpected workflow error: %v", err)
	}
	if maxSeen > 2 {
		t.Fatalf("expected MaxParallelSteps=2 to bound concurrency, saw %d", maxSeen)
	}
	if len(executed) != 5 {
		t.Fatalf("expected 5 executed steps, got %v", executed)
	}
	pos := make(map[string]int, len(executed))
	for i, id := range executed {
		pos[id] = i
	}
	for _, root := range []string{"create_a", "create_b", "create_c"} {
		if pos[root] > pos["run_d"] {
			t.Fatalf("expected %s before run_d, order=%v", root, executed)
		}
	}
	if pos["run_d"] > pos["promote"] {
		t.Fatalf("expected run_d before promote, order=%v", executed)
	}
}

func TestEnvApplyWorkflowFailureHaltsBeforePromote(t *testing.T) {
	var suite testsuite.WorkflowTestSuite
	env := suite.NewTestWorkflowEnvironment()

	var mu sync.Mutex
	var executed []string
	env.OnActivity(ExecStepActivity, mockAnything(), mockAnything()).Return(
		func(ctx context.Context, input ExecStepInput) (ExecStepResult, error) {
			mu.Lock()
			executed = append(executed, input.Step.StepID)
			mu.Unlock()
			if input.Step.StepID == "audit_orders" {
				return ExecStepResult{}, errors.New("audit failed: 3 violating rows")
			}
			return ExecStepResult{StepID: input.Step.StepID, Stdout: "ok"}, nil
		},
	)

	steps := []TemporalStepRequest{
		{StepID: "run_orders", StepKind: "RunFullRefresh", Model: "orders", RetrySafe: false},
		{
			StepID:    "audit_orders",
			StepKind:  "RunAudit",
			Model:     "orders",
			DependsOn: []string{"run_orders"},
			RetrySafe: false,
		},
		{
			StepID:    "promote",
			StepKind:  "PromoteEnvironment",
			Model:     "prod",
			DependsOn: []string{"audit_orders"},
			RetrySafe: true,
		},
	}

	env.ExecuteWorkflow(EnvApplyWorkflow, EnvApplyInput{
		Env:        "prod",
		WorkflowID: "env-apply-prod",
		DryRun:     true,
		Steps:      steps,
	})

	if !env.IsWorkflowCompleted() {
		t.Fatal("expected workflow completion")
	}
	if env.GetWorkflowError() == nil {
		t.Fatal("expected workflow failure when audit fails")
	}
	for _, id := range executed {
		if id == "promote" {
			t.Fatalf("PromoteEnvironment must never execute after audit failure: %v", executed)
		}
	}
}

func TestPlanAndApplyWorkflowApprovalAndRejection(t *testing.T) {
	// 1. Approval allows child EnvApplyWorkflow to run
	{
		var suite testsuite.WorkflowTestSuite
		env := suite.NewTestWorkflowEnvironment()
		env.RegisterWorkflow(EnvApplyWorkflow)

		env.OnActivity(ExportStepsActivity, mockAnything(), mockAnything()).Return(
			[]TemporalStepRequest{
				{StepID: "s1", StepKind: "RunFullRefresh", Model: "m1", RetrySafe: true},
				{StepID: "promote", StepKind: "PromoteEnvironment", Model: "prod", DependsOn: []string{"s1"}, RetrySafe: true},
			},
			nil,
		)
		var executed []string
		env.OnActivity(ExecStepActivity, mockAnything(), mockAnything()).Return(
			func(ctx context.Context, input ExecStepInput) (ExecStepResult, error) {
				executed = append(executed, input.Step.StepID)
				return ExecStepResult{StepID: input.Step.StepID, Stdout: "ok"}, nil
			},
		)

		env.RegisterDelayedCallback(func() {
			env.SignalWorkflow(ApprovalSignalName, ApprovalDecision{Approved: true, Approver: "alice"})
		}, 10*time.Millisecond)

		env.ExecuteWorkflow(PlanAndApplyWorkflow, PlanAndApplyInput{
			Export:          ExportStepsInput{ProjectDir: "examples/lakehouse", Env: "prod"},
			DryRun:          true,
			RequireApproval: true,
			ApprovalTimeout: time.Minute,
		})

		if err := env.GetWorkflowError(); err != nil {
			t.Fatalf("unexpected error on approved workflow: %v", err)
		}
		if len(executed) != 2 || executed[1] != "promote" {
			t.Fatalf("expected s1 then promote, got %v", executed)
		}
	}

	// 2. Rejection aborts before EnvApplyWorkflow starts
	{
		var suite testsuite.WorkflowTestSuite
		env := suite.NewTestWorkflowEnvironment()
		env.RegisterWorkflow(EnvApplyWorkflow)

		env.OnActivity(ExportStepsActivity, mockAnything(), mockAnything()).Return(
			[]TemporalStepRequest{
				{StepID: "s1", StepKind: "RunFullRefresh", Model: "m1", RetrySafe: true},
			},
			nil,
		)

		env.RegisterDelayedCallback(func() {
			env.SignalWorkflow(ApprovalSignalName, ApprovalDecision{
				Approved: false,
				Approver: "bob",
				Reason:   "schema drift check pending",
			})
		}, 10*time.Millisecond)

		env.ExecuteWorkflow(PlanAndApplyWorkflow, PlanAndApplyInput{
			Export:          ExportStepsInput{ProjectDir: "examples/lakehouse", Env: "prod"},
			DryRun:          true,
			RequireApproval: true,
			ApprovalTimeout: time.Minute,
		})

		if env.GetWorkflowError() == nil {
			t.Fatal("expected error when plan is rejected")
		}
	}
}

func TestMultiTenantApplyWorkflowFanOutAndPartialFailure(t *testing.T) {
	var suite testsuite.WorkflowTestSuite
	env := suite.NewTestWorkflowEnvironment()
	env.RegisterWorkflow(PlanAndApplyWorkflow)
	env.RegisterWorkflow(EnvApplyWorkflow)

	var mu sync.Mutex
	succeededTenants := make(map[string]bool)

	env.OnActivity(ExportStepsActivity, mockAnything(), mockAnything()).Return(
		func(ctx context.Context, input ExportStepsInput) ([]TemporalStepRequest, error) {
			slug := input.Vars["TENANT_SLUG"]
			return []TemporalStepRequest{
				{StepID: "run_" + slug, StepKind: "RunFullRefresh", Model: slug, RetrySafe: false},
			}, nil
		},
	)
	env.OnActivity(ExecStepActivity, mockAnything(), mockAnything()).Return(
		func(ctx context.Context, input ExecStepInput) (ExecStepResult, error) {
			slug := input.Vars["TENANT_SLUG"]
			if slug == "beta" {
				return ExecStepResult{}, errors.New("tenant beta quota exceeded")
			}
			mu.Lock()
			succeededTenants[slug] = true
			mu.Unlock()
			return ExecStepResult{StepID: input.Step.StepID, Stdout: "ok"}, nil
		},
	)

	env.ExecuteWorkflow(MultiTenantApplyWorkflow, MultiTenantApplyInput{
		ProjectDir:           "examples/multi_tenant",
		DryRun:               true,
		MaxConcurrentTenants: 2,
		ContinueOnError:      true,
		Tenants: []TenantApplyTarget{
			{TenantID: "acme", Env: "prod", Vars: map[string]string{"TENANT_SLUG": "acme"}},
			{TenantID: "beta", Env: "prod", Vars: map[string]string{"TENANT_SLUG": "beta"}},
			{TenantID: "gamma", Env: "prod", Vars: map[string]string{"TENANT_SLUG": "gamma"}},
		},
	})

	wfErr := env.GetWorkflowError()
	if wfErr == nil {
		t.Fatal("expected aggregated error when one tenant fails")
	}
	if !strings.Contains(wfErr.Error(), "1 of 3 tenant applies failed") {
		t.Fatalf("unexpected error message: %v", wfErr)
	}
	if !succeededTenants["acme"] || !succeededTenants["gamma"] || succeededTenants["beta"] {
		t.Fatalf("unexpected tenant outcomes: %v", succeededTenants)
	}
}

func mockAnything() interface{} {
	return mock.Anything
}
