package tools

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

func TestFeedbackTimeoutCannotApproveBashAndAllowsFreshDecision(t *testing.T) {
	s := builtinsForTest(t, "Bash", "AskUserQuestion")
	inv := Invocation{CWD: t.TempDir()}
	const command = `{"command":"printf approved > marker"}`
	const question = `{"questions":[{"question":"Proceed?"}]}`
	if r := execute(t, s, inv, "Bash", command); r.Success || !strings.Contains(r.Content, "No feedback port") {
		t.Fatalf("missing port: %+v", r)
	}
	inv.Ask = askFunc(func(context.Context, string, []Question, time.Duration) (string, error) {
		return "Dangerous command: y", context.DeadlineExceeded
	})
	if r := execute(t, s, inv, "Bash", command); r.Success || !strings.Contains(r.Content, "Feedback timeout") {
		t.Fatalf("stale approval: %+v", r)
	}
	if r := execute(t, s, inv, "AskUserQuestion", question); r.Success || !strings.Contains(r.Content, "Feedback timeout") {
		t.Fatalf("timed out question: %+v", r)
	}
	marker := filepath.Join(inv.CWD, "marker")
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("marker before approval: %v", err)
	}
	inv.Ask = askFunc(func(context.Context, string, []Question, time.Duration) (string, error) {
		return "Dangerous command: y", nil
	})
	if r := execute(t, s, inv, "Bash", command); !r.Success {
		t.Fatalf("retry: %+v", r)
	}
	if data, err := os.ReadFile(marker); err != nil || string(data) != "approved" {
		t.Fatalf("marker: %q %v", data, err)
	}
}

func TestBashCancellationAtExitDiscardsSpillsButNonzeroExitKeepsThem(t *testing.T) {
	s := builtinsForTest(t, "Bash")
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	inv := Invocation{
		Yolo: true, CWD: t.TempDir(),
		Truncation:  &Truncation{TempDir: t.TempDir(), MaxLength: 4, KeepChars: 1},
		MeasureBash: func(time.Duration) func() { return cancel },
	}
	const command = `{"command":"printf '前abc後'; printf 'error' >&2; exit 7"}`
	if _, err := s.Execute(ctx, inv, Call{Name: "Bash", Arguments: json.RawMessage(command)}); !errors.Is(err, context.Canceled) {
		t.Fatalf("interrupted: %v", err)
	}
	if files, err := os.ReadDir(inv.Truncation.TempDir); err != nil || len(files) != 0 {
		t.Fatalf("abandoned output: %v %v", files, err)
	}
	inv.MeasureBash = nil
	r := execute(t, s, inv, "Bash", command)
	if r.Success || !strings.HasPrefix(r.Content, "[exit code: 7 |") || !strings.Contains(r.Content, "\n後\n[stderr] e\n") || strings.Count(r.Content, "original length: 5 chars") != 2 {
		t.Fatalf("failed command: %+v", r)
	}
	if r.ModelText(inv.Truncation) != r.Content {
		t.Fatal("failure preview truncated twice")
	}
	files, err := os.ReadDir(inv.Truncation.TempDir)
	if err != nil || len(files) != 2 {
		t.Fatalf("retained output: %v %v", files, err)
	}
	want := map[string]bool{"前abc後": true, "error": true}
	for _, file := range files {
		path := filepath.Join(inv.Truncation.TempDir, file.Name())
		data, err := os.ReadFile(path)
		if err != nil || !strings.Contains(r.Content, path) || !want[string(data)] {
			t.Fatalf("saved stream: %q %v, preview: %s", data, err, r.Content)
		}
		delete(want, string(data))
	}
}

func TestBashTimeoutPreservesBothPartialStreams(t *testing.T) {
	inv := Invocation{CWD: t.TempDir(), Yolo: true, Truncation: &Truncation{MaxLength: 20, KeepChars: 5}}
	if err := syscall.Mkfifo(filepath.Join(inv.CWD, "blocked"), 0o600); err != nil {
		t.Fatal(err)
	}
	s := builtinsForTest(t, "Bash")
	r := execute(t, s, inv, "Bash", `{"command":"printf started; printf warning >&2; read line <blocked", "timeout":1}`)
	if r.ModelText(inv.Truncation) != r.Content {
		t.Fatal("timeout diagnostic truncated twice")
	}
	if r.Success || !strings.Contains(r.Content, "Command timed out") || !strings.Contains(r.Content, "(budget 1s)") ||
		!strings.HasSuffix(r.Content, "--- partial stdout ---\nstarted\n\n--- partial stderr ---\nwarning") {
		t.Fatalf("timeout: %+v", r)
	}
}
