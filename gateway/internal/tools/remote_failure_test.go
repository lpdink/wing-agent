package tools

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestRemoteRejectsInvalidBatchBeforePublishingAliases(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	sender := senderFunc(func(context.Context, RemoteRequest) error { return errors.New("unexpected dispatch") })
	host, err := remote.Attach("catalog", sender)
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Drop(host, "done")
	if _, err := remote.Attach(DefaultNamespace, sender); err == nil {
		t.Fatal("host claimed the builtin namespace")
	}
	if _, err := remote.Attach("catalog", sender); err == nil {
		t.Fatal("duplicate attachment displaced live host")
	}
	alias := "Lookup"
	first := Spec{
		Name: "lookup records", LLMName: &alias,
		Params: []Param{{Name: "keys", Type: "array", Items: json.RawMessage(`"string"`)}},
	}
	if err := ValidateRemoteSpec(first); err != nil {
		t.Fatal(err)
	}
	for _, invalid := range []Spec{
		{Name: "other.ref", LLMName: &alias},
		{Name: "Lookup", Params: []Param{{Name: "keys", Type: "array", Items: json.RawMessage(`"unknown"`)}}},
	} {
		if err := ValidateRemoteSpec(invalid); err == nil {
			t.Fatalf("accepted invalid spec %+v", invalid)
		}
		if _, err := remote.RegisterBatch(host, []Spec{first, invalid}); err == nil || len(registry.List()) != 0 {
			t.Fatalf("invalid batch: %v, catalog=%v", err, registry.List())
		}
	}
	if _, err := remote.RegisterBatch(host, []Spec{first, first}); err == nil || len(registry.List()) != 0 {
		t.Fatalf("duplicate batch: %v, catalog=%v", err, registry.List())
	}
	refs, err := remote.RegisterBatch(host, []Spec{first, {Name: "Lookup"}, {Name: "Clear"}})
	if err != nil {
		t.Fatal(err)
	}
	bindings, missing := registry.ResolveRefs(append(refs, "catalog.unknown"))
	if !slices.Equal(missing, []string{"catalog.unknown"}) || len(bindings) != 3 {
		t.Fatalf("refs=%v missing=%v", refs, missing)
	}
	if _, err := Bind(bindings); err == nil || !strings.Contains(err.Error(), "catalog.lookup records") || !strings.Contains(err.Error(), "catalog.Lookup") {
		t.Fatalf("alias collision = %v", err)
	}
	snapshot, err := Bind([]Binding{bindings[0], bindings[2]})
	if err != nil {
		t.Fatal(err)
	}
	if got := snapshot.RefsByLLMName(); !slices.Equal(got, []string{"catalog.Clear", "catalog.lookup records"}) {
		t.Fatalf("model order = %v", got)
	}
	if decl := snapshot.Declarations()[1]; decl.Name != alias || !strings.Contains(string(decl.Parameters), `"items":{"type":"string"}`) {
		t.Fatalf("aliased schema = %s %s", decl.Name, decl.Parameters)
	}
}

func TestRemoteSendFailureAndEarlyRepliesSettleOnlyOnce(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, func() time.Duration { return 3 * time.Second })
	var host *Host
	var calls []string
	sender := senderFunc(func(_ context.Context, req RemoteRequest) error {
		calls = append(calls, req.CallID)
		switch len(calls) {
		case 2:
			if !remote.Resolve(host, req.CallID, RemoteReply{IsError: true}) {
				t.Fatal("error reply rejected")
			}
		case 3:
			if !remote.Resolve(host, req.CallID, RemoteReply{Result: "recovered"}) {
				t.Fatal("success reply rejected")
			}
		}
		return errors.New("writer closed")
	})
	var err error
	host, err = remote.Attach("notes", sender)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := remote.RegisterBatch(host, []Spec{{Name: "Ping"}}); err != nil {
		t.Fatal(err)
	}
	binding, ok := registry.Resolve("notes.Ping")
	if !ok {
		t.Fatal("missing binding")
	}
	snapshot, err := Bind([]Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	var kinds []string
	inv := Invocation{OnToolError: func(kind string) { kinds = append(kinds, kind) }}
	for i, want := range []string{"failed to dispatch: connection error: writer closed", "remote tool error", "recovered"} {
		result := execute(t, snapshot, inv, "Ping", "")
		if result.Success != (i == 2) || !strings.Contains(result.Content, want) || len(calls) != i+1 || remote.Resolve(host, calls[i], RemoteReply{Result: "late"}) {
			t.Fatalf("call %d: %+v, ids=%v", i, result, calls)
		}
	}
	remote.Drop(host, "done")
	if result := execute(t, snapshot, inv, "Ping", ""); result.Success || !strings.Contains(result.Content, "is not connected") || len(calls) != 3 {
		t.Fatalf("disconnect: %+v, ids=%v", result, calls)
	}
	if !slices.Equal(kinds, []string{"remote_send_failed", "error", "error", "remote_unavailable", "error"}) {
		t.Fatalf("dispatch and tool errors = %v", kinds)
	}
}

func TestRemoteCancelledBeforeHostLookup(t *testing.T) {
	registry := NewRegistry()
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	var host *Host
	var remote *Remote
	remote = NewRemote(registry, func() time.Duration {
		// The call has passed Execute's first cancellation check.
		cancel()
		remote.Drop(host, "disconnected")
		return time.Second
	})
	var err error
	host, err = remote.Attach("notes", senderFunc(func(context.Context, RemoteRequest) error {
		t.Fatal("cancelled call sent")
		return nil
	}))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := remote.RegisterBatch(host, []Spec{{Name: "Ping"}}); err != nil {
		t.Fatal(err)
	}
	binding, _ := registry.Resolve("notes.Ping")
	snapshot, err := Bind([]Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	inv := Invocation{OnToolError: func(kind string) { t.Errorf("cancelled call recorded %s", kind) }}
	if _, err := snapshot.Execute(ctx, inv, Call{Name: "Ping"}); !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
}

type orderedRemoteSender struct {
	started  chan RemoteRequest
	release  chan struct{}
	finished chan struct{}
	mu       sync.Mutex
	events   []string
}

func (sender *orderedRemoteSender) SendToolCall(ctx context.Context, request RemoteRequest) error {
	sender.mu.Lock()
	sender.events = append(sender.events, "send:"+request.CallID)
	sender.mu.Unlock()
	sender.started <- request
	select {
	case <-sender.release:
	case <-ctx.Done():
		return ctx.Err()
	}
	sender.finished <- struct{}{}
	return nil
}

func (sender *orderedRemoteSender) CancelToolCall(callID string) {
	sender.mu.Lock()
	sender.events = append(sender.events, "cancel:"+callID)
	sender.mu.Unlock()
}

func (sender *orderedRemoteSender) recorded() []string {
	sender.mu.Lock()
	defer sender.mu.Unlock()
	return slices.Clone(sender.events)
}

func TestRemoteRegisterBatchOrdersCancelAfterRequestAndRecordsAbortKind(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	sender := &orderedRemoteSender{
		started: make(chan RemoteRequest, 1), release: make(chan struct{}),
		finished: make(chan struct{}, 1),
	}
	host, err := remote.Attach("ordered", sender)
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Drop(host, "done")
	if _, err := remote.RegisterBatch(host, []Spec{{Name: "Ping"}}); err != nil {
		t.Fatal(err)
	}
	binding, ok := registry.Resolve("ordered.Ping")
	if !ok {
		t.Fatal("missing binding")
	}
	snapshot, err := Bind([]Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	kinds := make(chan string, 4)
	done := make(chan Result, 1)
	go func() {
		result, err := snapshot.Execute(t.Context(), Invocation{OnToolError: func(kind string) { kinds <- kind }}, Call{Name: "Ping"})
		if err != nil {
			t.Errorf("Execute: %v", err)
		}
		done <- result
	}()
	request := <-sender.started
	removed := make(chan error, 1)
	go func() {
		_, err := remote.RegisterBatch(host, nil)
		removed <- err
	}()
	select {
	case <-sender.finished:
		t.Fatal("sender finished before test released it")
	case <-time.After(30 * time.Millisecond):
	}
	if events := sender.recorded(); len(events) != 1 {
		t.Fatalf("cancel raced ahead of in-flight request: %v", events)
	}
	close(sender.release)
	<-sender.finished
	if err := <-removed; err != nil {
		t.Fatal(err)
	}
	if result := <-done; result.Success || !strings.Contains(result.Content, "aborted") {
		t.Fatalf("aborted call result = %+v", result)
	}
	select {
	case kind := <-kinds:
		if kind != "remote_unavailable" {
			t.Fatalf("abort error kind = %q", kind)
		}
	case <-time.After(time.Second):
		t.Fatal("aborted call did not record an error kind")
	}
	events := sender.recorded()
	if len(events) != 2 || events[0] != "send:"+request.CallID || events[1] != "cancel:"+request.CallID {
		t.Fatalf("send/cancel order = %v", events)
	}
}

func TestRemoteDropRecordsAbortedErrorKind(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	var host *Host
	started := make(chan RemoteRequest, 1)
	sender := senderFunc(func(_ context.Context, request RemoteRequest) error {
		started <- request
		return nil
	})
	var err error
	host, err = remote.Attach("drop-kind", sender)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := remote.RegisterBatch(host, []Spec{{Name: "Ping"}}); err != nil {
		t.Fatal(err)
	}
	binding, _ := registry.Resolve("drop-kind.Ping")
	snapshot, err := Bind([]Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	kinds := make(chan string, 2)
	done := make(chan Result, 1)
	go func() {
		result, err := snapshot.Execute(t.Context(), Invocation{OnToolError: func(kind string) { kinds <- kind }}, Call{Name: "Ping"})
		if err != nil {
			t.Errorf("Execute: %v", err)
		}
		done <- result
	}()
	<-started
	remote.Drop(host, "host closed")
	if result := <-done; result.Success || !strings.Contains(result.Content, "aborted") {
		t.Fatalf("drop result = %+v", result)
	}
	if kind := <-kinds; kind != "remote_unavailable" {
		t.Fatalf("drop error kind = %q", kind)
	}
}

type holdSendSender struct{ started chan RemoteRequest }

func (s *holdSendSender) SendToolCall(ctx context.Context, request RemoteRequest) error {
	select {
	case s.started <- request:
	default:
	}
	<-ctx.Done()
	return ctx.Err()
}

func TestRemoteQueuedCallAbortsBeforeDispatch(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	sender := &holdSendSender{started: make(chan RemoteRequest, 1)}
	host, err := remote.Attach("queued", sender)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := remote.RegisterBatch(host, []Spec{{Name: "Ping"}}); err != nil {
		t.Fatal(err)
	}
	binding, _ := registry.Resolve("queued.Ping")
	snapshot, err := Bind([]Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	type outcome struct {
		result Result
		err    error
	}
	results := make(chan outcome, 2)
	inv := Invocation{}
	for range 2 {
		go func() {
			result, err := snapshot.Execute(t.Context(), inv, Call{Name: "Ping"})
			results <- outcome{result, err}
		}()
	}
	<-sender.started
	deadline := time.Now().Add(time.Second)
	for {
		remote.registry.mu.Lock()
		queued := len(host.pending)
		remote.registry.mu.Unlock()
		if queued == 2 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("second call did not queue: pending=%d", queued)
		}
		time.Sleep(time.Millisecond)
	}
	remote.Drop(host, "host closed")
	for range 2 {
		got := readChannel(t, results)
		if got.err != nil || got.result.Success || !strings.Contains(got.result.Content, "aborted") {
			t.Fatalf("queued call outcome: result=%+v err=%v", got.result, got.err)
		}
	}
}

type failingCancelSender struct {
	request RemoteRequest
	cancel  chan string
}

func (s *failingCancelSender) SendToolCall(_ context.Context, request RemoteRequest) error {
	s.request = request
	return errors.New("writer closed")
}

func (s *failingCancelSender) CancelToolCall(callID string) { s.cancel <- callID }

func TestRemoteSendFailureQueuesCancellationAfterAttempt(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	sender := &failingCancelSender{cancel: make(chan string, 1)}
	host, err := remote.Attach("failing-cancel", sender)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := remote.RegisterBatch(host, []Spec{{Name: "Ping"}}); err != nil {
		t.Fatal(err)
	}
	binding, _ := registry.Resolve("failing-cancel.Ping")
	snapshot, err := Bind([]Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	result, err := snapshot.Execute(t.Context(), Invocation{}, Call{Name: "Ping"})
	if err != nil || result.Success || !strings.Contains(result.Content, "failed to dispatch") {
		t.Fatalf("send failure outcome: result=%+v err=%v", result, err)
	}
	if callID := readChannel(t, sender.cancel); callID != sender.request.CallID {
		t.Fatalf("cancelled %q after send attempt %q", callID, sender.request.CallID)
	}
}
