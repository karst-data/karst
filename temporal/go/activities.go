package karsttemporal

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"go.temporal.io/sdk/activity"
)

// ExecStepInput wraps a zero-secret TemporalStepRequest together with target execution mode.
type ExecStepInput struct {
	ProjectDir string              `json:"project_dir,omitempty"`
	Env        string              `json:"env,omitempty"`
	Vars       map[string]string   `json:"vars,omitempty"`
	StatePath  string              `json:"state_path,omitempty"`
	DryRun     bool                `json:"dry_run"`
	Step       TemporalStepRequest `json:"step"`
	StepIndex  int                 `json:"step_index"`
}

// ExecStepResult captures structured output returned by `karst exec-step`.
type ExecStepResult struct {
	StepID string `json:"step_id"`
	Stdout string `json:"stdout"`
}

// CancelStepInput cancels a live Doris query by connection ID and/or query attribution tag.
type CancelStepInput struct {
	ConnectionID uint32 `json:"connection_id,omitempty"`
	QueryTag     string `json:"query_tag,omitempty"`
	DryRun       bool   `json:"dry_run"`
}

type karstConnectedEvent struct {
	Event        string  `json:"event"`
	StepID       string  `json:"step_id"`
	ConnectionID *uint32 `json:"connection_id"`
	QueryTag     string  `json:"query_tag"`
}

func appendVarArgs(args []string, vars map[string]string) []string {
	if len(vars) == 0 {
		return args
	}
	keys := make([]string, 0, len(vars))
	for k := range vars {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	for _, k := range keys {
		args = append(args, "--var", fmt.Sprintf("%s=%s", k, vars[k]))
	}
	return args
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
		if dorisTLS := os.Getenv("KARST_DORIS_TLS"); dorisTLS != "" {
			args = append(args, "--doris-tls", dorisTLS)
		}
		if dorisCA := os.Getenv("KARST_DORIS_CA_CERT"); dorisCA != "" {
			args = append(args, "--doris-ca-cert", dorisCA)
		}
		if dorisAuth := os.Getenv("KARST_DORIS_AUTH"); dorisAuth != "" {
			args = append(args, "--doris-auth", dorisAuth)
		}
		if dorisToken := os.Getenv("KARST_DORIS_TOKEN"); dorisToken != "" {
			args = append(args, "--doris-token", dorisToken)
		}
	}
	return args
}

func runCancelStepCLI(ctx context.Context, input CancelStepInput) error {
	karstBin := os.Getenv("KARST_BIN")
	if karstBin == "" {
		karstBin = "karst"
	}

	args := []string{"cancel-step"}
	if input.ConnectionID != 0 {
		args = append(args, "--connection-id", strconv.FormatUint(uint64(input.ConnectionID), 10))
	} else if strings.TrimSpace(input.QueryTag) != "" {
		args = append(args, "--query-tag", input.QueryTag)
	} else {
		return fmt.Errorf("cancel-step requires ConnectionID or QueryTag")
	}
	args = appendDorisEnvArgs(args, input.DryRun)

	cmd := exec.CommandContext(ctx, karstBin, args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("karst cancel-step failed (%w): %s", err, stderr.String())
	}
	return nil
}

// ExecStepActivity writes `input.Step` directly to a temporary JSON file and
// invokes `karst exec-step --payload <tmp.json> --emit-events`, resolving Doris
// credentials exclusively from worker environment variables so secrets never enter
// Temporal workflow history. On activity/workflow cancellation, it invokes
// `karst cancel-step` (`KILL QUERY`) before terminating the child process.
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

	args := []string{"exec-step", "--payload", payloadPath, "--emit-events"}
	if input.ProjectDir != "" {
		args = append(args, "--project", input.ProjectDir)
	}
	if input.Env != "" {
		args = append(args, "--env", input.Env)
	}
	args = appendVarArgs(args, input.Vars)
	if input.StatePath != "" {
		args = append(args, "--state", input.StatePath)
	}
	args = appendDorisEnvArgs(args, input.DryRun)

	cmd := exec.Command(karstBin, args...)
	var stdout bytes.Buffer
	cmd.Stdout = &stdout
	stderrPipe, err := cmd.StderrPipe()
	if err != nil {
		return ExecStepResult{}, fmt.Errorf("attach stderr pipe: %w", err)
	}
	if err := cmd.Start(); err != nil {
		return ExecStepResult{}, fmt.Errorf("start karst exec-step: %w", err)
	}

	var mu sync.Mutex
	hb := StepHeartbeat{
		StepID:   input.Step.StepID,
		QueryTag: fmt.Sprintf("plan=%s model=%s step=%s", input.Step.PlanID, input.Step.Model, input.Step.StepID),
	}
	var stderrBuf bytes.Buffer

	stderrDone := make(chan struct{})
	go func() {
		defer close(stderrDone)
		scanner := bufio.NewScanner(stderrPipe)
		for scanner.Scan() {
			line := scanner.Text()
			if rawEvt, ok := strings.CutPrefix(line, "KARST_EVENT "); ok {
				var evt karstConnectedEvent
				if jsonErr := json.Unmarshal([]byte(rawEvt), &evt); jsonErr == nil && evt.Event == "connected" {
					mu.Lock()
					if evt.ConnectionID != nil {
						hb.ConnectionID = *evt.ConnectionID
					}
					if evt.QueryTag != "" {
						hb.QueryTag = evt.QueryTag
					}
					snap := hb
					mu.Unlock()
					activity.RecordHeartbeat(ctx, snap)
					continue
				}
			}
			mu.Lock()
			stderrBuf.WriteString(line)
			stderrBuf.WriteByte('\n')
			mu.Unlock()
		}
	}()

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
				mu.Lock()
				snap := hb
				mu.Unlock()
				activity.RecordHeartbeat(ctx, snap)
			}
		}
	}()

	waitCh := make(chan error, 1)
	go func() {
		<-stderrDone
		waitCh <- cmd.Wait()
	}()

	select {
	case err = <-waitCh:
		close(done)
		if err != nil {
			mu.Lock()
			errOut := stderrBuf.String()
			mu.Unlock()
			return ExecStepResult{}, fmt.Errorf("karst exec-step failed (%w): %s", err, errOut)
		}
		return ExecStepResult{
			StepID: input.Step.StepID,
			Stdout: stdout.String(),
		}, nil
	case <-ctx.Done():
		close(done)
		mu.Lock()
		snap := hb
		mu.Unlock()
		cancelCtx, cancelFn := context.WithTimeout(context.Background(), 10*time.Second)
		_ = runCancelStepCLI(cancelCtx, CancelStepInput{
			ConnectionID: snap.ConnectionID,
			QueryTag:     snap.QueryTag,
			DryRun:       input.DryRun,
		})
		cancelFn()
		if cmd.Process != nil {
			_ = cmd.Process.Kill()
		}
		<-waitCh
		return ExecStepResult{}, ctx.Err()
	}
}

// CancelStepActivity invokes `karst cancel-step` so Temporal workflow cancellation or
// cleanup can issue `KILL QUERY` against Doris FE by connection ID or query tag.
func CancelStepActivity(ctx context.Context, input CancelStepInput) error {
	return runCancelStepCLI(ctx, input)
}

// ExportStepsInput configures dynamic plan compilation via `karst export-steps` inside a Temporal activity.
type ExportStepsInput struct {
	ProjectDir string            `json:"project_dir"`
	Env        string            `json:"env,omitempty"`
	Vars       map[string]string `json:"vars,omitempty"`
	StatePath  string            `json:"state_path,omitempty"`
	WorkflowID string            `json:"workflow_id,omitempty"`
	Select     string            `json:"select,omitempty"`
	StartTS    string            `json:"start_ts,omitempty"`
	EndTS      string            `json:"end_ts,omitempty"`
	LiveDDLDir string            `json:"live_ddl_dir,omitempty"`
	Restate    bool              `json:"restate,omitempty"`
	TaskQueue  string            `json:"task_queue,omitempty"`
}

// ExportStepsActivity runs `karst export-steps` and unmarshals the resulting DAG step payloads.
func ExportStepsActivity(ctx context.Context, input ExportStepsInput) ([]TemporalStepRequest, error) {
	karstBin := os.Getenv("KARST_BIN")
	if karstBin == "" {
		karstBin = "karst"
	}

	args := []string{"export-steps", input.ProjectDir}
	if input.Env != "" {
		args = append(args, "--env", input.Env)
	}
	args = appendVarArgs(args, input.Vars)
	if input.StatePath != "" {
		args = append(args, "--state", input.StatePath)
	}
	if input.WorkflowID != "" {
		args = append(args, "--workflow-id", input.WorkflowID)
	}
	if input.Select != "" {
		args = append(args, "--select", input.Select)
	}
	if input.StartTS != "" {
		args = append(args, "--start", input.StartTS)
	}
	if input.EndTS != "" {
		args = append(args, "--end", input.EndTS)
	}
	if input.LiveDDLDir != "" {
		args = append(args, "--live-ddl-dir", input.LiveDDLDir)
	}
	if input.Restate {
		args = append(args, "--restate")
	}
	if input.TaskQueue != "" {
		args = append(args, "--task-queue", input.TaskQueue)
	}

	cmd := exec.CommandContext(ctx, karstBin, args...)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		return nil, fmt.Errorf("karst export-steps failed (%w): %s", err, stderr.String())
	}

	var steps []TemporalStepRequest
	if err := json.Unmarshal(stdout.Bytes(), &steps); err != nil {
		return nil, fmt.Errorf("decode export-steps JSON: %w", err)
	}
	return steps, nil
}
