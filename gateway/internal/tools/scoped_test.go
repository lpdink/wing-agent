package tools

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"
)

func TestScopedToolsPinAttachmentAndSchema(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	sender := senderFunc(func(_ context.Context, req RemoteRequest) error {
		t.Errorf("stale dispatch to new attachment: %+v", req)
		return errors.New("misrouted")
	})
	old, err := remote.Attach("same", sender)
	if err != nil {
		t.Fatal(err)
	}
	const schema = `{"type":"object","properties":{"number":{"const":9007199254740993}}}`
	spec := Declaration{Name: "lookup", Parameters: json.RawMessage(schema)}
	bindings, err := remote.ScopedTools(old, "prompt", []Declaration{spec}, func(id string) { t.Errorf("unexpected cancel %s", id) })
	if err != nil {
		t.Fatal(err)
	}
	snapshot, err := Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	clear(spec.Parameters)
	if got := snapshot.Declarations(); len(got) != 1 || string(got[0].Parameters) != schema || len(registry.List()) != 0 {
		t.Fatalf("lost private declaration: %+v", got)
	}
	remote.Drop(old, "closed")
	fresh, err := remote.Attach("same", sender)
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Drop(fresh, "closed")
	result := execute(t, snapshot, Invocation{SessionID: "s"}, "lookup", "{}")
	if result.Success || !strings.Contains(result.Content, "unavailable") || len(fresh.pending) != 0 {
		t.Fatalf("stale scope after reconnect: %+v", result)
	}
}

func TestScopedCancelWhileSendingSettlesOnce(t *testing.T) {
	for _, replyFirst := range []bool{false, true} {
		ctx, cancel := context.WithCancel(t.Context())
		remote := NewRemote(NewRegistry(), func() time.Duration { return 5 * time.Second })
		requests := make(chan RemoteRequest, 1)
		host, err := remote.Attach("owner", senderFunc(func(ctx context.Context, request RemoteRequest) error {
			requests <- request
			<-ctx.Done()
			return ctx.Err()
		}))
		if err != nil {
			cancel()
			t.Fatal(err)
		}
		var cancelled []string
		bindings, err := remote.ScopedTools(host, "prompt", []Declaration{{Name: "lookup", Parameters: json.RawMessage(`{"type":"object"}`)}},
			func(id string) { cancelled = append(cancelled, id) })
		if err != nil {
			cancel()
			t.Fatal(err)
		}
		done := make(chan error, 1)
		go func() {
			_, err := bindings[0].handler(ctx, Invocation{SessionID: "sid"}, json.RawMessage(`{}`))
			done <- err
		}()
		request := readChannel(t, requests)
		if replyFirst && !remote.finish(host, request.CallID, remoteResult{}) {
			t.Error("early reply rejected")
		}
		cancel()
		err = readChannel(t, done)
		if replyFirst {
			if err != nil || len(cancelled) != 0 {
				t.Fatalf("cancelled completed call: %v, %v", err, cancelled)
			}
		} else if !errors.Is(err, context.Canceled) || len(cancelled) != 1 || cancelled[0] != request.CallID {
			t.Fatalf("missing cancel: %v, %v", err, cancelled)
		}
		if remote.finish(host, request.CallID, remoteResult{}) || len(host.pending) != 0 {
			t.Fatal("pending call survived settlement")
		}
		remote.Drop(host, "closed")
	}
}
