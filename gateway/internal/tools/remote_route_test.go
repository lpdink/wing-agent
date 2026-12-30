package tools

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"
)

// RegisterBatch mirrors the HTTP default for fixtures without a separate host ID.
func (r *Remote) RegisterBatch(host *Host, specs []Spec) ([]string, error) {
	return r.RegisterHost(host, host.clientID, specs)
}

func TestRemoteHostHandoffKeepsConnectionOwnership(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	attach := func(id string) (*Host, <-chan RemoteRequest) {
		t.Helper()
		requests := make(chan RemoteRequest, 1)
		host, err := remote.Attach(id, senderFunc(func(_ context.Context, request RemoteRequest) error {
			requests <- request
			return nil
		}))
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { remote.Drop(host, "done") })
		return host, requests
	}
	old, first := attach("desk")
	tools := []Spec{{Name: "Echo", InputSchema: json.RawMessage(`{"type":"object","properties":{"z":{},"a":{}}}`)}}
	if _, err := remote.RegisterBatch(old, tools); err != nil {
		t.Fatal(err)
	}
	binding, _ := registry.Resolve("desk.Echo")
	start := func() <-chan Output {
		done := make(chan Output, 1)
		go func() {
			out, err := binding.handler(t.Context(), Invocation{}, nil)
			if err != nil {
				t.Errorf("dispatch: %v", err)
			}
			done <- out
		}()
		return done
	}
	late, _ := attach("slow")
	fresh, second := attach("socket.2")
	if _, err := remote.RegisterBatch(fresh, tools); err == nil {
		t.Fatal("dotted client ID used as implicit host ID")
	}
	if _, err := remote.RegisterHost(fresh, "desk", []Spec{{Name: "A"}, {Name: "A"}}); err == nil {
		t.Fatal("accepted duplicate batch")
	}
	oldDone := start()
	oldCall := readChannel(t, first)
	if _, err := remote.RegisterBatch(old, tools); err != nil {
		t.Fatal(err)
	}
	if refs, err := remote.RegisterHost(fresh, "desk", nil); err != nil || len(refs) != 0 || len(registry.List()) != 0 {
		t.Fatalf("empty catalog takeover: %v, %v", refs, err)
	}
	for _, stale := range []*Host{old, late} {
		if _, err := remote.RegisterHost(stale, "desk", tools); !errors.Is(err, ErrHostSuperseded) {
			t.Fatalf("stale publication: %v", err)
		}
	}
	// The previously resolved handler must follow an equivalent replacement.
	tools[0].InputSchema = json.RawMessage(`{ "properties": {"a":{}, "z":{}}, "type":"object" }`)
	if refs, err := remote.RegisterHost(fresh, "desk", tools); err != nil || !slices.Equal(refs, []string{"desk.Echo"}) {
		t.Fatalf("fresh publication: %v, %v", refs, err)
	}
	if _, err := remote.RegisterHost(fresh, "another", tools); err == nil || len(registry.List()) != 1 {
		t.Fatal("one connection published multiple namespaces")
	}
	newDone := start()
	newCall := readChannel(t, second)
	if remote.Resolve(old, newCall.CallID, RemoteReply{}) || remote.Resolve(fresh, oldCall.CallID, RemoteReply{}) {
		t.Fatal("cross-connection reply accepted")
	}
	if !remote.Resolve(old, oldCall.CallID, RemoteReply{Result: "old"}) || readChannel(t, oldDone).Content != "old" {
		t.Fatal("lost original reply")
	}
	remote.Drop(old, "old closed")
	if _, ok := registry.Resolve("desk.Echo"); !ok || !remote.Resolve(fresh, newCall.CallID, RemoteReply{Result: "new"}) || readChannel(t, newDone).Content != "new" {
		t.Fatal("old drop affected new catalog or call")
	}
	remote.Drop(fresh, "fresh closed")
	if _, err := remote.RegisterHost(late, "desk", tools); err == nil || len(registry.List()) != 0 || len(remote.routes) != 0 {
		t.Fatalf("old attachment reclaimed a withdrawn catalog: %v", err)
	}
}

func TestRemoteFirstClaimAfterSuccessorExits(t *testing.T) {
	for _, empty := range []bool{false, true} {
		t.Run(fmt.Sprintf("empty=%t", empty), func(t *testing.T) {
			registry := NewRegistry()
			remote := NewRemote(registry, nil)
			old := attachIdle(t, remote, "old")
			current := attachIdle(t, remote, "current")
			tools := []Spec{{Name: "Echo"}}
			catalog := tools
			if empty {
				catalog = nil
			}
			if _, err := remote.RegisterHost(current, "desk", catalog); err != nil {
				t.Fatal(err)
			}
			remote.Drop(current, "closed")
			if remote.withdrawn["desk"] != current.sequence || len(remote.routes) != 0 || len(registry.List()) != 0 {
				t.Fatalf("withdrawal retained more than the last sequence or lost it: %v", remote.withdrawn)
			}
			for range 2 {
				if _, err := remote.RegisterHost(old, "desk", tools); !errors.Is(err, ErrHostSuperseded) {
					t.Fatalf("stale registration: %v", err)
				}
				if len(remote.withdrawn)+len(remote.routes)+len(registry.List()) != 0 {
					t.Fatal("stale claim published tools or pinned an obsolete sequence")
				}
			}
			fresh := attachIdle(t, remote, "fresh")
			if _, err := remote.RegisterHost(fresh, "desk", tools); err != nil || remote.routes["desk"] != fresh {
				t.Fatalf("fresh registration: %v", err)
			}
		})
	}
}

func attachIdle(t *testing.T, remote *Remote, id string) *Host {
	t.Helper()
	host, err := remote.Attach(id, senderFunc(func(context.Context, RemoteRequest) error {
		return errors.New("unexpected dispatch")
	}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { remote.Drop(host, "done") })
	return host
}

func TestRemoteWithdrawnSequencesExpireWithEligibleConnections(t *testing.T) {
	remote := NewRemote(NewRegistry(), nil)
	oldest := attachIdle(t, remote, "oldest")
	withdraw := func(id string) {
		t.Helper()
		host := attachIdle(t, remote, id)
		if _, err := remote.RegisterBatch(host, nil); err != nil {
			t.Fatal(err)
		}
		remote.Drop(host, "closed")
	}
	withdraw("first")
	middle := attachIdle(t, remote, "middle")
	withdraw("second")
	newest := attachIdle(t, remote, "newest")
	if _, err := remote.RegisterHost(newest, "second", []Spec{{Name: "X"}, {Name: "X"}}); err == nil || len(remote.withdrawn) != 2 {
		t.Fatalf("failed publication disturbed claims: %v, %v", err, remote.withdrawn)
	}
	remote.Drop(oldest, "closed")
	if len(remote.withdrawn) != 1 || remote.withdrawn["second"] == 0 {
		t.Fatalf("wrong sequence retained: %v", remote.withdrawn)
	}
	if _, err := remote.RegisterHost(newest, "second", nil); err != nil || len(remote.withdrawn) != 0 {
		t.Fatalf("successor did not replace offline record: %v, %v", err, remote.withdrawn)
	}
	remote.Drop(newest, "closed")
	if remote.withdrawn["second"] != newest.sequence {
		t.Fatalf("lost newest publication: %v", remote.withdrawn)
	}
	if _, err := remote.RegisterHost(middle, "first", nil); err != nil || len(remote.withdrawn) != 0 {
		t.Fatalf("naming last eligible connection did not release records: %v, %v", err, remote.withdrawn)
	}
}

func TestRemoteDispatchChecksResolvedDeclaration(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	var host *Host
	var calls int
	sender := senderFunc(func(_ context.Context, req RemoteRequest) error {
		calls++
		remote.Resolve(host, req.CallID, RemoteReply{Result: "accepted"})
		return nil
	})
	host, err := remote.Attach("wire", sender)
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Drop(host, "done")
	register := func(spec Spec) {
		t.Helper()
		if _, err := remote.RegisterHost(host, "desk", []Spec{spec}); err != nil {
			t.Fatal(err)
		}
	}
	original := Spec{Name: "Echo", InputSchema: json.RawMessage(`{"type":"object","properties":{"x":{"const":9007199254740993}}}`)}
	register(original)
	binding, _ := registry.Resolve("desk.Echo")
	for _, replacement := range []Spec{
		{Name: "Echo", LLMName: new("Changed"), InputSchema: original.InputSchema},
		{Name: "Echo", InputSchema: json.RawMessage(`{"type":"object","properties":{"x":{"const":9007199254740992}}}`)},
	} {
		register(replacement)
		if _, err := binding.handler(t.Context(), Invocation{}, nil); err == nil || !strings.Contains(err.Error(), "declaration changed") || calls != 0 {
			t.Fatalf("dispatched stale declaration: calls=%d, err=%v", calls, err)
		}
	}
	original.Description = "updated"
	register(original)
	if out, err := binding.handler(t.Context(), Invocation{}, nil); err != nil || out.Content != "accepted" || calls != 1 {
		t.Fatalf("description-only refresh: %+v, %v, calls=%d", out, err, calls)
	}
}

func TestRemoteQueuedCallRejectsChangedInput(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	host, err := remote.Attach("desk", senderFunc(func(context.Context, RemoteRequest) error {
		return errors.New("unexpected send")
	}))
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Drop(host, "done")
	if _, err := remote.RegisterBatch(host, []Spec{{Name: "Echo"}}); err != nil {
		t.Fatal(err)
	}
	binding, _ := registry.Resolve("desk.Echo")
	host.sendMu.Lock()
	unlock := sync.OnceFunc(host.sendMu.Unlock)
	defer unlock()
	done := make(chan error, 1)
	go func() {
		_, err := binding.handler(t.Context(), Invocation{}, nil)
		done <- err
	}()
	deadline := time.Now().Add(3 * time.Second)
	for {
		registry.mu.Lock()
		queued := len(host.pending) == 1
		registry.mu.Unlock()
		if queued {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("call did not queue")
		}
		time.Sleep(time.Millisecond)
	}
	// Keep the call queued across an equivalent refresh before changing its input.
	equivalent := Spec{Name: "Echo", InputSchema: json.RawMessage(`{ "required": [], "properties": {}, "type": "object" }`)}
	if _, err := remote.RegisterBatch(host, []Spec{equivalent}); err != nil || len(host.pending) != 1 {
		t.Fatalf("equivalent input removed a queued call: %v", err)
	}
	changed := Spec{Name: "Echo", Params: []Param{{Name: "message", Type: "string"}}}
	if _, err := remote.RegisterBatch(host, []Spec{changed}); err != nil {
		t.Fatal(err)
	}
	unlock()
	if err := readChannel(t, done); err == nil || !strings.Contains(err.Error(), "aborted") {
		t.Fatalf("queued call after schema drift: %v", err)
	}
}

func TestRemoteConcurrentClaimsFollowAttachmentOrder(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	sender := senderFunc(func(context.Context, RemoteRequest) error { return errors.New("unexpected send") })
	var wg sync.WaitGroup
	var hosts [32]*Host
	for i := range hosts {
		host, err := remote.Attach(fmt.Sprintf("client-%d", i), sender)
		if err != nil {
			t.Fatal(err)
		}
		hosts[i] = host
		wg.Go(func() {
			_, err := remote.RegisterHost(host, "desk", []Spec{{Name: "Echo", Description: host.clientID}})
			if err != nil && !errors.Is(err, ErrHostSuperseded) {
				t.Errorf("publish: %v", err)
			}
		})
	}
	wg.Wait()
	if entries := registry.List(); len(entries) != 1 || entries[0].Description != hosts[len(hosts)-1].clientID {
		t.Fatalf("newest attachment lost: %v", entries)
	}
	for _, host := range hosts {
		wg.Go(func() { remote.Drop(host, "done") })
	}
	wg.Wait()
	if len(remote.clients)+len(remote.routes)+len(remote.withdrawn)+len(registry.namespaces) != 0 || remote.oldestUnnamed != 0 {
		t.Fatal("offline routing state leaked")
	}
}
