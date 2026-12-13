package karsttemporal

import (
	"fmt"
	"os"

	"go.temporal.io/sdk/client"
	"go.temporal.io/sdk/worker"
)

// DefaultTaskQueue matches the default queue emitted by `karst export-steps`.
const DefaultTaskQueue = "karst-env-apply"

// RunWorker connects to Temporal and starts a worker hosting Karst workflows
// and activities until interrupted.
func RunWorker() error {
	hostPort := os.Getenv("TEMPORAL_ADDRESS")
	if hostPort == "" {
		hostPort = client.DefaultHostPort
	}
	namespace := os.Getenv("TEMPORAL_NAMESPACE")
	if namespace == "" {
		namespace = client.DefaultNamespace
	}
	taskQueue := os.Getenv("KARST_TASK_QUEUE")
	if taskQueue == "" {
		taskQueue = DefaultTaskQueue
	}

	c, err := client.Dial(client.Options{
		HostPort:  hostPort,
		Namespace: namespace,
	})
	if err != nil {
		return fmt.Errorf("dial temporal client: %w", err)
	}
	defer c.Close()

	w := worker.New(c, taskQueue, worker.Options{})
	w.RegisterWorkflow(EnvApplyWorkflow)
	w.RegisterWorkflow(EnvGcWorkflow)
	w.RegisterWorkflow(PlanAndApplyWorkflow)
	w.RegisterWorkflow(MultiTenantApplyWorkflow)
	w.RegisterActivity(ExportStepsActivity)
	w.RegisterActivity(ExecStepActivity)
	w.RegisterActivity(CancelStepActivity)

	return w.Run(worker.InterruptCh())
}
