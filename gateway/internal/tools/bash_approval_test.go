package tools

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestInterruptedBashDecisionCannotElevateTheSession(t *testing.T) {
	s := builtinsForTest(t, "Bash")
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	inv := Invocation{
		CWD: t.TempDir(), Model: "test-model",
		SetYolo: func(bool) { t.Fatal("canceled decision changed session permissions") },
	}
	inv.Ask = askFunc(func(context.Context, string, []Question, time.Duration) (string, error) {
		cancel()
		return "Dangerous command: yolo", nil
	})
	const command = `{"command":"printf '%s' \"$WING_MODEL_NAME\" > result"}`
	if _, err := s.Execute(ctx, inv, Call{Name: "Bash", Arguments: json.RawMessage(command)}); !errors.Is(err, context.Canceled) {
		t.Fatalf("interruption: %v", err)
	}
	inv.Ask = askFunc(func(context.Context, string, []Question, time.Duration) (string, error) { return AskCancelToken, nil })
	if r := execute(t, s, inv, "Bash", command); r.Success || r.Content != "❌ Command rejected by user." {
		t.Fatalf("dismissed: %+v", r)
	}
	path := filepath.Join(inv.CWD, "result")
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Fatalf("command ran without approval: %v", err)
	}
	inv.Ask = askFunc(func(context.Context, string, []Question, time.Duration) (string, error) {
		return "Dangerous command: y", nil
	})
	if r := execute(t, s, inv, "Bash", command); !r.Success {
		t.Fatalf("approved: %+v", r)
	}
	if data, err := os.ReadFile(path); err != nil || string(data) != inv.Model {
		t.Fatalf("command output: %q %v", data, err)
	}
}

func TestInvalidBashRuleFailsBeforePromptOrSpawn(t *testing.T) {
	s := builtinsForTest(t, "Bash")
	const invalid = `^git (?:status|diff))$`
	for _, tc := range []struct {
		name     string
		patterns []string
		want     string
	}{
		{"before match", []string{invalid, `^mkdir build$`}, "safe_command_patterns[0]: unbalanced parenthesis"},
		{"after miss", []string{`^mkdir other$`, invalid}, "safe_command_patterns[1]: unbalanced parenthesis"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rules, diagnostics := CompileBashRules(tc.patterns)
			if len(diagnostics) != 1 || !strings.Contains(diagnostics[0].Error(), tc.want) {
				t.Fatalf("rules: %v", diagnostics)
			}
			inv := Invocation{CWD: t.TempDir(), BashRules: rules}
			inv.Ask = askFunc(func(context.Context, string, []Question, time.Duration) (string, error) {
				t.Fatal("asked for approval after policy failure")
				return "", nil
			})
			inv.MeasureBash = func(time.Duration) func() {
				t.Error("spawned command after policy failure")
				return nil
			}
			r := execute(t, s, inv, "Bash", `{"command":"mkdir build"}`)
			if r.Success || !strings.Contains(r.Content, tc.want) {
				t.Fatalf("policy error: %+v", r)
			}
			if _, err := os.Stat(filepath.Join(inv.CWD, "build")); !os.IsNotExist(err) {
				t.Fatalf("side effect after invalid rule: %v", err)
			}
		})
	}
}
