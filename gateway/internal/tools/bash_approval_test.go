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

func TestBashApprovalIsPerCallAndCoversEntireCommand(t *testing.T) {
	s := builtinsForTest(t, "Bash")
	const command = "printf first >> marker;\nprintf second >> marker"
	answers := []string{
		"y", " \n", "\x1cother\u2028\x1fDangerous command: \u3000Y\x1f",
		"Dangerous command: n", "\x1f" + AskCancelToken + "\x1c",
		"\x1eDangerous command: \x1f" + UnansweredAnswer + "\x1f",
	}
	asks, starts := 0, 0
	inv := Invocation{CWD: t.TempDir(), CallID: "call", SetYolo: func(bool) { t.Fatal("unexpected permission change") },
		Ask: askFunc(func(_ context.Context, id string, questions []Question, timeout time.Duration) (string, error) {
			if id != "call" || timeout != FeedbackTimeout || asks >= len(answers) || len(questions) != 1 {
				t.Fatalf("unexpected confirmation %q: %+v", id, questions)
			}
			q := questions[0]
			retry := asks == 1 || asks == 2
			if q.Header != confirmHeader || q.ID != "dangerous_command" || strings.Contains(q.Question, command) == retry {
				t.Fatalf("confirmation: %+v", q)
			}
			asks++
			return answers[asks-1], nil
		}),
		MeasureBash: func(budget time.Duration) func() {
			starts++
			if budget != time.Second {
				t.Fatalf("budget %v", budget)
			}
			return nil
		},
	}
	args, err := json.Marshal(map[string]any{"command": command, "timeout": 1})
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 4; i++ {
		r := execute(t, s, inv, "Bash", string(args))
		if r.Success != (i == 0) || i != 0 && r.Content != "❌ Command rejected by user." || asks != i+3 || starts != 1 {
			t.Fatalf("attempt %d: %+v, asks %d, starts %d", i, r, asks, starts)
		}
		if data, err := os.ReadFile(filepath.Join(inv.CWD, "marker")); err != nil || string(data) != "firstsecond" {
			t.Fatalf("marker %q, %v", data, err)
		}
	}
}

func TestBashDoesNotTrimCommandsForApproval(t *testing.T) {
	s := builtinsForTest(t, "Bash")
	inv := Invocation{CWD: t.TempDir()}
	for _, raw := range []string{`{"command":" "}`, `{"command":"\u001c"}`, `{"command":"\u3000"}`} {
		if r := execute(t, s, inv, "Bash", raw); r.Success || !strings.Contains(r.Content, "No feedback port") {
			t.Fatalf("%s: %+v", raw, r)
		}
	}
	if r := execute(t, s, inv, "Bash", `{"command":""}`); !r.Success {
		t.Fatalf("empty: %+v", r)
	}
}

func TestBashModelIDIsBatchLocal(t *testing.T) {
	t.Setenv("WING_MODEL_ID", "outer")
	s := builtinsForTest(t, "Bash")
	for _, id := range []string{"", "configured-id"} {
		r := execute(t, s, Invocation{CWD: t.TempDir(), Yolo: true, ModelID: id, Model: "upstream"}, "Bash", `{"command":"printf '%s/%s' \"$WING_MODEL_ID\" \"$WING_MODEL_NAME\""}`)
		if !r.Success || !strings.HasSuffix(r.Content, "\n"+id+"/upstream") {
			t.Fatalf("batch %q: %+v", id, r)
		}
	}
}
