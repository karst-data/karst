package karsttemporal

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"strconv"
	"time"

	"go.temporal.io/sdk/activity"
)

// ExecStepInput wraps a zero-secret TemporalStepRequest together with target execution mode.
type ExecStepInput struct {
	StatePath string              `json:"state_path,omitempty"`
	DryRun    bool                `json:"dry_run"`
	Step      TemporalStepRequest `json:"step"`
	StepIndex int                 `json:"step_index"`
}

// ExecStepResult captures structured output returned by `karst exec-step`.
type ExecStepResult struct {
	StepID string `json:"step_id"`
	Stdout string `json:"stdout"`
}

func appendDorisEnvArgs(args []string, dryRun bool) []string {
	if dryRun {
		return append(args, "--dry-run")
	}
	if dorisHost := os.Getenv("KARST_DORIS_HOST"); dorisHost != "" {
		args = append(args, "--doris-host", dorisHost)
		if dorisPort := os.Getenv("KARST_DORIS_PORT"); dorisPort != "" {
			args = append(args, "--doris-port", dorisPort)
		}
		if dorisUser := os.Getenv("KARST_DORIS_USER"); dorisUser != "" {
			args = append(args, "--doris-user", dorisUser)
		}
		if dorisPass := os.Getenv("KARST_DORIS_PASSWORD"); dorisPass != "" {
			args = append(args, "--doris-password", dorisPass)
		}
		if dorisDB := os.Getenv("KARST_DORIS_DB"); dorisDB != "" {
			args = append(args, "--doris-db", dorisDB)
		}
	}
	return args
}

// ExecStepActivity writes `input.Step` directly to a temporary JSON file and
// invokes `karst exec-step --payload <tmp.json>`, resolving Doris credentials
// exclusively from worker environment variables so secrets never enter Temporal
// workflow history.
func ExecStepActivity(ctx context.Context, input ExecStepInput) (ExecStepResult, error) {
	tmpFile, err := os.CreateTemp("", "karst-step-*.json")
	if err != nil {
		return ExecStepResult{}, fmt.Errorf("create temp payload file: %w", err)
	}
	payloadPath := tmpFile.Name()
	defer os.Remove(payloadPath)

	raw, err := json.Marshal(input.Step)
	if err != nil {
		_ = tmpFile.Close()
		return ExecStepResult{}, fmt.Errorf("marshal step payload: %w", err)
	}
	if _, err := tmpFile.Write(raw); err != nil {
		_ = tmpFile.Close()
		return ExecStepResult{}, fmt.Errorf("write step payload: %w", err)
	}
	if err := tmpFile.Close(); err != nil {
		return ExecStepResult{}, fmt.Errorf("close step payload: %w", err)
	}

	karstBin := os.Getenv("KARST_BIN")
	if karstBin == "" {
		karstBin = "karst"
	}

	args := []string{"exec-step", "--payload", payloadPath}
	if input.StatePath != "" {
		args = append(args, "--state", input.StatePath)
	}
	args = appendDorisEnvArgs(args, input.DryRun)

	done := make(chan struct{})
	go func() {
		ticker := time.NewTicker(15 * time.Second)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-done:
				return
			case <-ticker.C:
				activity.RecordHeartbeat(ctx, input.Step.StepID)
			}
		}
	}()

	cmd := exec.CommandContext(ctx, karstBin, args...)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr

	err = cmd.Run()
	close(done)
	if err != nil {
		return ExecStepResult{}, fmt.Errorf("karst exec-step failed (%w): %s", err, stderr.String())
	}

	return ExecStepResult{
		StepID: input.Step.StepID,
		Stdout: stdout.String(),
	}, nil
}

// CancelStepActivity invokes `karst cancel-step --connection-id <id>` so Temporal
// workflow cancellation or cleanup can issue `KILL QUERY` against Doris FE.
func CancelStepActivity(ctx context.Context, connectionID uint32, dryRun bool) error {
	karstBin := os.Getenv("KARST_BIN")
	if karstBin == "" {
		karstBin = "karst"
	}

	args := []string{"cancel-step", "--connection-id", strconv.FormatUint(uint64(connectionID), 10)}
	args = appendDorisEnvArgs(args, dryRun)

	cmd := exec.CommandContext(ctx, karstBin, args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("karst cancel-step failed (%w): %s", err, stderr.String())
	}
	return nil
}
