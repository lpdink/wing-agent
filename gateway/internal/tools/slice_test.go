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

type askFunc func(context.Context, string, []Question, time.Duration) (string, error)

func (f askFunc) Ask(ctx context.Context, callID string, questions []Question, timeout time.Duration) (string, error) {
	return f(ctx, callID, questions, timeout)
}

func TestBashAsksBeforeSpawnAndStartsTimingAfterApproval(t *testing.T) {
	cwd := t.TempDir()
	t.Setenv("WING_SESSION_ID", "stale")
	asks := 0
	measured, stopped, yolo := false, false, false
	inv := Invocation{SessionID: "actual", CallID: "bash-1", CWD: cwd,
		SetYolo: func(value bool) { yolo = value },
		MeasureBash: func(budget time.Duration) func() {
			if budget != 3*time.Second || asks != 2 {
				t.Fatalf("measurement budget=%v, asks=%d", budget, asks)
			}
			measured = true
			return func() { stopped = true }
		},
		Ask: askFunc(func(_ context.Context, call string, questions []Question, timeout time.Duration) (string, error) {
			if call != "bash-1" || timeout != FeedbackTimeout || len(questions) != 1 {
				t.Fatalf("bad ask: %q %#v %v", call, questions, timeout)
			}
			if _, err := os.Stat(filepath.Join(cwd, "marker")); !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("side effect before consent: %v", err)
			}
			asks++
			if asks == 1 {
				return "y", nil
			}
			if questions[0].Question != "⚠️ Please choose one of the options." {
				t.Fatalf("retry question: %+v", questions[0])
			}
			return "Dangerous command: yolo", nil
		}),
	}
	out, err := bash(t.Context(), inv, json.RawMessage(`{"command":"printf '%s' \"$WING_SESSION_ID\" > marker; cat marker", "timeout":3}`))
	if err != nil || !strings.HasSuffix(out.Content, "\nactual") || !yolo || !measured || !stopped {
		t.Fatalf("Bash = %+v, %v; yolo=%t, measure=%t/%t", out, err, yolo, measured, stopped)
	}
}

func TestAskNormalizesOptionsAndAnswers(t *testing.T) {
	inv := Invocation{CallID: "ask-2", Ask: askFunc(func(_ context.Context, call string, questions []Question, timeout time.Duration) (string, error) {
		if call != "ask-2" || timeout != FeedbackTimeout || len(questions) != 2 || !questions[0].MultiSelect || questions[0].Options[0].Label != "A" || questions[1].ID != "q2" || questions[1].Header != "q2" {
			t.Fatalf("Ask got %+v, %q, %v", questions, call, timeout)
		}
		return "First: answer: A\r\nq2: B", nil
	})}
	out, err := askUser(t.Context(), inv, json.RawMessage(`{"questions":[{"id":"one","header":"First", "question":"Question?","multiSelect":true,"options":[" A "]},{"question":"Free text?"}]}`))
	if err != nil || out.Content != "answer: A\nB" {
		t.Fatalf("Ask = %+v, %v", out, err)
	}
}

type senderFunc func(context.Context, RemoteRequest) error

func (f senderFunc) SendToolCall(ctx context.Context, request RemoteRequest) error {
	return f(ctx, request)
}

func readChannel[T any](t *testing.T, ch <-chan T) T {
	t.Helper()
	select {
	case value := <-ch:
		return value
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for test observation")
	}
	var zero T
	return zero
}

func TestRemoteAtomicBatchAndReconnect(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	requests := make(chan RemoteRequest, 4)
	sender := senderFunc(func(_ context.Context, request RemoteRequest) error { requests <- request; return nil })
	old, err := remote.Attach("org.host", sender)
	if err != nil {
		t.Fatal(err)
	}
	other, err := remote.Attach("other", sender)
	if err != nil {
		t.Fatal(err)
	}
	spec := Spec{Name: "Echo"}
	if refs, err := remote.RegisterHost(old, "org-host", []Spec{spec}); err != nil || len(refs) != 1 || refs[0] != "org-host.Echo" {
		t.Fatalf("Register = %v, %v", refs, err)
	}
	// An invalid replacement leaves the previous catalog intact.
	if _, err := remote.RegisterHost(old, "org-host", []Spec{{Name: "Extra"}, {Name: "bad.ref"}}); err == nil || len(registry.List()) != 1 {
		t.Fatalf("invalid replacement mutated catalog: %v, %+v", err, registry.List())
	}
	binding, ok := registry.Resolve("org-host.Echo")
	if !ok {
		t.Fatal("registered ref unavailable")
	}
	snapshot, err := Bind([]Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	call := Call{Name: "Echo", Arguments: json.RawMessage(`{"payload":9007199254740993,"extra":null}`)}
	results := make(chan Result, 1)
	invoke := func() { result, _ := snapshot.Execute(t.Context(), Invocation{}, call); results <- result }
	go invoke()
	first := readChannel(t, requests)
	if first.Name != "Echo" || string(first.Arguments) != string(call.Arguments) {
		t.Fatalf("request %+v", first)
	}
	if remote.Resolve(other, first.CallID, RemoteReply{Result: "stolen"}) {
		t.Fatal("accepted cross-host result")
	}
	// Replacing the catalog removes Echo and aborts its pending call.
	if _, err := remote.RegisterHost(old, "org-host", []Spec{{Name: "Extra"}}); err != nil {
		t.Fatal(err)
	}
	if result := readChannel(t, results); result.Success || !strings.Contains(result.Content, "aborted: tool 'Echo' unavailable") {
		t.Fatalf("replacement result %+v", result)
	}
	if entries := registry.List(); len(entries) != 1 || entries[0].Ref != "org-host.Extra" {
		t.Fatalf("replacement catalog %+v", entries)
	}
	if result := execute(t, snapshot, Invocation{}, "Echo", ""); result.Success || result.Content != "Tool is not available on host: org-host.Echo" {
		t.Fatalf("stale snapshot executed removed tool: %+v", result)
	}
	// Drop settles a second in-flight call and withdraws the namespace.
	extra, ok := registry.Resolve("org-host.Extra")
	if !ok {
		t.Fatal("replacement binding missing")
	}
	extraSnapshot, _ := Bind([]Binding{extra})
	go func() {
		result, _ := extraSnapshot.Execute(t.Context(), Invocation{}, Call{Name: "Extra"})
		results <- result
	}()
	second := readChannel(t, requests)
	if second.CallID == first.CallID || remote.Resolve(other, second.CallID, RemoteReply{Result: "stolen"}) {
		t.Fatal("incorrect connection ownership")
	}
	remote.Drop(old, "connection closed")
	if result := readChannel(t, results); result.Success || !strings.Contains(result.Content, "aborted: connection closed") {
		t.Fatalf("drop result %+v", result)
	}
	if len(registry.List()) != 0 || len(snapshot.Declarations()) != 1 {
		t.Fatal("catalog or immutable snapshot lost its ownership boundary")
	}
	fresh, err := remote.Attach("org.host", sender)
	if err != nil {
		t.Fatal(err)
	}
	remote.Drop(old, "late drop")
	if _, err := remote.RegisterHost(old, "org-host", []Spec{{Name: "Stale"}}); err == nil || len(registry.List()) != 0 {
		t.Fatalf("stale registration mutated replacement: %v, %+v", err, registry.List())
	}
	if _, err := remote.RegisterHost(fresh, "org-host", []Spec{{Name: "Echo"}}); err != nil {
		t.Fatal(err)
	}
	binding, ok = registry.Resolve("org-host.Echo")
	if !ok {
		t.Fatal("fresh binding missing")
	}
	freshSnapshot, _ := Bind([]Binding{binding})
	go func() {
		result, _ := freshSnapshot.Execute(t.Context(), Invocation{}, call)
		results <- result
	}()
	third := readChannel(t, requests)
	if third.CallID == first.CallID || remote.Resolve(old, third.CallID, RemoteReply{Result: "stolen"}) || !remote.Resolve(fresh, third.CallID, RemoteReply{Result: "ok"}) || remote.Resolve(fresh, third.CallID, RemoteReply{Result: "twice"}) {
		t.Fatal("incorrect connection generation or settlement")
	}
	if result := readChannel(t, results); !result.Success || result.Content != "ok" {
		t.Fatalf("reconnected result %+v", result)
	}
}

func TestRemoteCancellationDuringSendAndReply(t *testing.T) {
	for _, blockSend := range []bool{true, false} {
		registry := NewRegistry()
		remote := NewRemote(registry, func() time.Duration { return 80 * time.Millisecond })
		requests := make(chan RemoteRequest, 1)
		host, err := remote.Attach("host", senderFunc(func(ctx context.Context, request RemoteRequest) error {
			requests <- request
			if blockSend {
				<-ctx.Done()
				return ctx.Err()
			}
			return nil
		}))
		if err != nil {
			t.Fatal(err)
		}
		if _, err := remote.RegisterBatch(host, []Spec{{Name: "Echo"}}); err != nil {
			t.Fatal(err)
		}
		binding, _ := registry.Resolve("host.Echo")
		for _, cancelCall := range []bool{true, false} {
			ctx, cancel := context.WithCancel(t.Context())
			errs := make(chan error, 1)
			var kinds []string
			inv := Invocation{OnToolError: func(kind string) { kinds = append(kinds, kind) }}
			go func() { _, err := binding.handler(ctx, inv, json.RawMessage(`{}`)); errs <- err }()
			request := readChannel(t, requests)
			if cancelCall {
				cancel()
			}
			err := readChannel(t, errs)
			cancel()
			if cancelCall && !errors.Is(err, context.Canceled) || !cancelCall && (err == nil || !strings.Contains(err.Error(), "timed out")) {
				t.Fatalf("blockSend=%t cancel=%t: %v", blockSend, cancelCall, err)
			}
			if cancelCall && len(kinds) != 0 || !cancelCall && (len(kinds) != 1 || kinds[0] != "remote_timeout") {
				t.Fatalf("blockSend=%t cancel=%t errors=%v", blockSend, cancelCall, kinds)
			}
			if remote.Resolve(host, request.CallID, RemoteReply{Result: "late"}) || len(host.pending) != 0 {
				t.Fatal("pending call leaked")
			}
		}
	}
}

func TestRemoteSharesSendAndReplyDeadline(t *testing.T) {
	const timeout = 250 * time.Millisecond
	for _, lateReply := range []bool{false, true} {
		registry := NewRegistry()
		remote := NewRemote(registry, func() time.Duration { return timeout })
		var host *Host
		var sendDeadline time.Time
		var lateAccepted bool
		sender := senderFunc(func(ctx context.Context, request RemoteRequest) error {
			sendDeadline, _ = ctx.Deadline()
			if lateReply {
				<-ctx.Done()
				lateAccepted = remote.Resolve(host, request.CallID, RemoteReply{Result: "too late"})
				return ctx.Err()
			}
			time.Sleep(180 * time.Millisecond)
			return nil
		})
		var err error
		host, err = remote.Attach("test", sender)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := remote.RegisterBatch(host, []Spec{{Name: "Echo"}}); err != nil {
			t.Fatal(err)
		}
		binding, _ := registry.Resolve("test.Echo")
		_, err = binding.handler(t.Context(), Invocation{}, json.RawMessage(`{}`))
		if err == nil || !strings.Contains(err.Error(), "timed out") || lateAccepted {
			t.Fatalf("lateReply=%t accepted=%t err=%v", lateReply, lateAccepted, err)
		}
		if extra := time.Since(sendDeadline); extra > 120*time.Millisecond {
			t.Fatalf("reply got an extra budget: %v", extra)
		}
	}
}

func TestRemoteAcceptsReplyDuringSend(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	var host *Host
	var err error
	host, err = remote.Attach("fast", senderFunc(func(_ context.Context, request RemoteRequest) error {
		if !remote.Resolve(host, request.CallID, RemoteReply{Result: "fast reply"}) {
			t.Fatal("rejected reply before sender acknowledgement")
		}
		return nil
	}))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := remote.RegisterBatch(host, []Spec{{Name: "Echo"}}); err != nil {
		t.Fatal(err)
	}
	binding, _ := registry.Resolve("fast.Echo")
	out, err := binding.handler(t.Context(), Invocation{}, json.RawMessage(`{}`))
	if err != nil || out.Content != "fast reply" {
		t.Fatalf("reply %+v, %v", out, err)
	}
}

func TestBashReasksOnBlankFeedbackBeforeRejectingUnanswered(t *testing.T) {
	const prompt = "⚠️ Please choose one of the options."
	answers := []string{"yes", "\n   \n", "\x1c", "Dangerous command: " + UnansweredAnswer + "\n\nDangerous command: " + UnansweredAnswer}
	cwd := t.TempDir()
	asks := 0
	inv := Invocation{CallID: "bash-reask", CWD: cwd, Ask: askFunc(func(_ context.Context, callID string, questions []Question, _ time.Duration) (string, error) {
		if callID != "bash-reask" || len(questions) != 1 || (asks > 0 && questions[0].Question != prompt) || asks >= len(answers) {
			t.Fatalf("ask %d = %q %+v", asks, callID, questions)
		}
		answer := answers[asks]
		asks++
		return answer, nil
	})}
	_, err := bash(t.Context(), inv, json.RawMessage(`{"command":"printf unexpected > marker"}`))
	if err == nil || err.Error() != "❌ Command rejected by user." || asks != len(answers) {
		t.Fatalf("Bash = %v after %d asks", err, asks)
	}
	if _, err := os.Stat(filepath.Join(cwd, "marker")); !os.IsNotExist(err) {
		t.Fatalf("command ran before approval: %v", err)
	}
}

func TestAskValidatesEntireBatchBeforePrompting(t *testing.T) {
	s := builtinsForTest(t, "AskUserQuestion")
	prompts := 0
	inv := Invocation{Ask: askFunc(func(_ context.Context, _ string, questions []Question, _ time.Duration) (string, error) {
		prompts++
		if len(questions) != 2 || questions[0].ID != "q1" || questions[1].Options[0].Description != "nearby" {
			t.Fatalf("questions: %+v", questions)
		}
		return AskCancelToken, nil
	})}
	const first = `{"questions":[{"question":"Start?"},`
	for _, tc := range []struct{ second, reason string }{
		{`{"id":"q1","question":"Where?"}`, "Duplicate question id: 'q1'"},
		{`{"question":"Where?","options":["East",{"label":" East "}]}`, "duplicate option labels"},
		{`{"question":"Where?","options":[["East","West"]]}`, "malformed option: ['East', 'West']"},
	} {
		if r := execute(t, s, inv, "AskUserQuestion", first+tc.second+`]}`); r.Success || !strings.Contains(r.Content, tc.reason) || prompts != 0 {
			t.Fatalf("rejected batch: %+v, prompts=%d", r, prompts)
		}
	}
	const fixed = `{"question":"Where?","options":[{"label":"East","description":"nearby"},"West"]}]}`
	if r := execute(t, s, inv, "AskUserQuestion", first+fixed); !r.Success || !strings.Contains(r.Content, "User cancelled") || prompts != 1 {
		t.Fatalf("corrected batch: %+v, prompts=%d", r, prompts)
	}
}
