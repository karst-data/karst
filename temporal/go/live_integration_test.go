//go:build integration

package karsttemporal

import (
	"context"
	"fmt"
	"os"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	"go.temporal.io/sdk/client"
	"go.temporal.io/sdk/worker"
)

func TestLiveTemporalParallelDagAndCancel(t *testing.T) {
	hostPort := os.Getenv("TEMPORAL_ADDRESS")
	if hostPort == "" {
		hostPort = client.DefaultHostPort
	}
	namespace := os.Getenv("TEMPORAL_NAMESPACE")
	if namespace == "" {
		namespace = client.DefaultNamespace
	}

	c, err := client.Dial(client.Options{
		HostPort:  hostPort,
		Namespace: namespace,
	})
	require.NoError(t, err)
	defer c.Close()

	taskQueue := fmt.Sprintf("karst-it-%d", time.Now().UnixNano())
	w := worker.New(c, taskQueue, worker.Options{})
	w.RegisterWorkflow(EnvApplyWorkflow)
	w.RegisterWorkflow(PlanAndApplyWorkflow)
	w.RegisterActivity(ExecStepActivity)
	w.RegisterActivity(CancelStepActivity)
	require.NoError(t, w.Start())
	defer w.Stop()

	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	// 1. Bounded parallel DAG execution against live Temporal server
	wfID := fmt.Sprintf("env-apply-it-par-%d", time.Now().UnixNano())
	run, err := c.ExecuteWorkflow(
		ctx,
		client.StartWorkflowOptions{
			ID:        wfID,
			TaskQueue: taskQueue,
		},
		EnvApplyWorkflow,
		EnvApplyInput{
			Env:              "dev",
			WorkflowID:       wfID,
			DryRun:           true,
			MaxParallelSteps: 2,
			Steps: []TemporalStepRequest{
				{
					PlanID:         "plan_it",
					WorkflowID:     wfID,
					EnvName:        "dev",
					StepID:         "step_a",
					StepKind:       "CreatePhysicalTable",
					Model:          "lakehouse.silver.a",
					TaskQueue:      taskQueue,
					WriteSemantics: "ddl",
					RetrySafe:      true,
					SQL:            "SELECT 1;",
				},
				{
					PlanID:         "plan_it",
					WorkflowID:     wfID,
					EnvName:        "dev",
					StepID:         "step_b",
					StepKind:       "CreatePhysicalTable",
					Model:          "lakehouse.silver.b",
					TaskQueue:      taskQueue,
					WriteSemantics: "ddl",
					RetrySafe:      true,
					SQL:            "SELECT 1;",
				},
				{
					PlanID:         "plan_it",
					WorkflowID:     wfID,
					EnvName:        "dev",
					StepID:         "promote_1",
					StepKind:       "PromoteEnvironment",
					Model:          "dev",
					TaskQueue:      taskQueue,
					DependsOn:      []string{"step_a", "step_b"},
					WriteSemantics: "ddl",
					RetrySafe:      true,
					SQL:            "SELECT 1;",
				},
			},
		},
	)
	require.NoError(t, err)

	var results []ExecStepResult
	require.NoError(t, run.Get(ctx, &results))
	require.Len(t, results, 3)

	// 2. Live cancellation propagation
	cancelWfID := fmt.Sprintf("env-apply-it-cancel-%d", time.Now().UnixNano())
	cancelRun, err := c.ExecuteWorkflow(
		ctx,
		client.StartWorkflowOptions{
			ID:        cancelWfID,
			TaskQueue: taskQueue,
		},
		EnvApplyWorkflow,
		EnvApplyInput{
			Env:        "dev",
			WorkflowID: cancelWfID,
			DryRun:     true,
			Steps: []TemporalStepRequest{
				{
					PlanID:         "plan_it_cancel",
					WorkflowID:     cancelWfID,
					EnvName:        "dev",
					StepID:         "step_long",
					StepKind:       "RunFullRefresh",
					Model:          "lakehouse.silver.a",
					TaskQueue:      taskQueue,
					WriteSemantics: "full_replace",
					RetrySafe:      true,
					SQL:            "SELECT 1;",
				},
			},
		},
	)
	require.NoError(t, err)
	require.NoError(t, c.CancelWorkflow(ctx, cancelWfID, cancelRun.GetRunID()))
	_ = cancelRun.Get(ctx, nil)
}
