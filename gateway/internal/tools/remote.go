package tools

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"regexp"
	"slices"
	"strings"
	"time"
)

const DefaultRemoteTimeout = 1800 * time.Second

// RemoteRequest is the domain request a transport maps to a tool_call_request frame.
type RemoteRequest struct {
	CallID    string          `json:"call_id"`
	Name      string          `json:"name"`
	Arguments json.RawMessage `json:"arguments"`
}

// Sender queues or sends via the connection's single writer. It must be safe
// for concurrent calls and return promptly when ctx is cancelled.
type Sender interface {
	SendToolCall(ctx context.Context, request RemoteRequest) error
}

// Host identifies one attachment, even if the same client ID reconnects.
type Host struct {
	clientID string
	sender   Sender
	ctx      context.Context
	stop     context.CancelFunc
	pending  map[string]*pendingCall
}

type pendingCall struct {
	ctx      context.Context
	deadline time.Time
	done     chan remoteResult
}

type remoteResult struct {
	text string
	err  error
}

// Remote owns connection attachments and in-flight calls. Timeout is read
// once per dispatch from the call site so config reloads need no mutation here.
type Remote struct {
	registry *Registry
	hosts    map[string]*Host
	timeout  func() time.Duration
}

func NewRemote(registry *Registry, timeout func() time.Duration) *Remote {
	return &Remote{registry: registry, hosts: make(map[string]*Host), timeout: timeout}
}

func (r *Remote) Attach(clientID string, sender Sender) (*Host, error) {
	if clientID == "" || sender == nil {
		return nil, fmt.Errorf("client ID and sender are required")
	}
	if clientID == DefaultNamespace {
		return nil, fmt.Errorf("client_id 'default' is reserved")
	}
	r.registry.mu.Lock()
	defer r.registry.mu.Unlock()
	if r.hosts[clientID] != nil {
		return nil, fmt.Errorf("client_id '%s' already in use", clientID)
	}
	ctx, stop := context.WithCancel(context.Background())
	host := &Host{clientID: clientID, sender: sender, ctx: ctx, stop: stop, pending: make(map[string]*pendingCall)}
	r.hosts[clientID] = host
	return host, nil
}

// Drop aborts calls owned by this connection and withdraws its namespace in
// the same critical section. A repeated drop cannot affect a replacement.
func (r *Remote) Drop(host *Host, reason string) {
	if host == nil {
		return
	}
	r.registry.mu.Lock()
	defer r.registry.mu.Unlock()
	if r.hosts[host.clientID] != host {
		return
	}
	for callID, call := range host.pending {
		call.done <- remoteResult{err: fail("remote tool call aborted: %s", reason)}
		delete(host.pending, callID)
	}
	delete(r.hosts, host.clientID)
	delete(r.registry.namespaces, host.clientID)
	host.stop()
}

var llmNamePattern = regexp.MustCompile(`^[a-zA-Z0-9_-]{1,64}$`)

// ValidateRemoteSpec lets the HTTP adapter classify invalid specs before any
// lookup or attempted catalog mutation.
func ValidateRemoteSpec(spec Spec) error {
	switch trimmed := strings.TrimSpace(spec.Name); {
	case trimmed == "":
		return fmt.Errorf("tool name must not be empty")
	case trimmed != spec.Name:
		return fmt.Errorf("tool name must not have leading/trailing whitespace")
	case strings.Contains(spec.Name, "."):
		return fmt.Errorf("tool name must not contain '.'")
	}
	const grammar = "^[a-zA-Z0-9_-]{1,64}$ (provider function-name grammar)"
	if spec.LLMName != nil && !llmNamePattern.MatchString(*spec.LLMName) {
		return fmt.Errorf("llm_name must match %s", grammar)
	}
	if !llmNamePattern.MatchString(spec.EffectiveName()) {
		return fmt.Errorf("effective LLM-visible name (llm_name or name) must match %s", grammar)
	}
	_, err := spec.declaration()
	return err
}

// RegisterBatch attaches specs to the active host selected by the HTTP
// client ID. The entire batch is visible together or no entries are added.
func (r *Remote) RegisterBatch(clientID string, specs []Spec) ([]string, error) {
	bindings := make([]Binding, 0, len(specs))
	refs := make([]string, 0, len(specs))
	seen := make(map[string]int, len(specs))
	var duplicates []string
	for _, spec := range specs {
		if err := ValidateRemoteSpec(spec); err != nil {
			return nil, err
		}
		seen[spec.Name]++
		if seen[spec.Name] == 2 {
			duplicates = append(duplicates, spec.Name)
		}
		binding, err := newBinding(clientID, spec, func(ctx context.Context, _ Invocation, args json.RawMessage) (Output, error) {
			return r.dispatch(ctx, clientID, spec.Name, args)
		})
		if err != nil {
			return nil, err
		}
		bindings = append(bindings, binding)
		refs = append(refs, binding.entry.Ref)
	}
	r.registry.mu.Lock()
	defer r.registry.mu.Unlock()
	if r.hosts[clientID] == nil {
		return nil, fmt.Errorf("client '%s' has no active WebSocket connection", clientID)
	}
	if len(duplicates) > 0 {
		slices.Sort(duplicates)
		for i, name := range duplicates {
			duplicates[i] = "'" + name + "'"
		}
		return nil, fmt.Errorf("duplicate tool names in request: [%s]", strings.Join(duplicates, ", "))
	}
	if err := r.registry.registerLocked(clientID, bindings); err != nil {
		return nil, err
	}
	return refs, nil
}

// Resolve accepts at most one result from the exact connection to which the
// request was sent. Late, duplicate and cross-connection replies return false.
func (r *Remote) Resolve(host *Host, callID, result string, isError bool) bool {
	if host == nil {
		return false
	}
	r.registry.mu.Lock()
	defer r.registry.mu.Unlock()
	if r.hosts[host.clientID] != host {
		return false
	}
	call := host.pending[callID]
	if call == nil || call.ctx.Err() != nil || (!call.deadline.IsZero() && !time.Now().Before(call.deadline)) {
		return false
	}
	delete(host.pending, callID)
	if isError {
		if result == "" {
			result = "remote tool error"
		}
		call.done <- remoteResult{err: ToolError(result)}
	} else {
		call.done <- remoteResult{text: result}
	}
	return true
}

func (r *Remote) dispatch(ctx context.Context, clientID, name string, args json.RawMessage) (Output, error) {
	timeout := DefaultRemoteTimeout
	if r.timeout != nil {
		timeout = r.timeout()
	}
	var idBytes [16]byte
	_, _ = rand.Read(idBytes[:])
	callID := hex.EncodeToString(idBytes[:])
	call := &pendingCall{ctx: ctx, done: make(chan remoteResult, 1)}
	r.registry.mu.Lock()
	host := r.hosts[clientID]
	if host == nil {
		r.registry.mu.Unlock()
		return Output{}, fail("remote tool '%s' unavailable: client '%s' is not connected", name, clientID)
	}
	host.pending[callID] = call
	r.registry.mu.Unlock()
	defer func() {
		r.registry.mu.Lock()
		delete(host.pending, callID)
		r.registry.mu.Unlock()
	}()

	sendCtx, cancel := context.WithTimeout(ctx, timeout)
	stop := context.AfterFunc(host.ctx, cancel)
	err := host.sender.SendToolCall(sendCtx, RemoteRequest{CallID: callID, Name: name, Arguments: args})
	sendErr := sendCtx.Err()
	stop()
	cancel()
	if err != nil || sendErr != nil {
		r.registry.mu.Lock()
		delete(host.pending, callID)
		r.registry.mu.Unlock()
		select {
		case outcome := <-call.done:
			return Output{Content: outcome.text}, outcome.err
		default:
		}
		if ctx.Err() != nil {
			return Output{}, ctx.Err()
		}
		if sendErr == context.DeadlineExceeded {
			return Output{}, remoteTimeout(name, timeout)
		}
		if err == nil {
			err = sendErr
		}
		return Output{}, fail("remote tool '%s' failed to dispatch: connection error: %v", name, err)
	}

	timer := time.NewTimer(timeout)
	defer timer.Stop()
	r.registry.mu.Lock()
	call.deadline = time.Now().Add(timeout)
	r.registry.mu.Unlock()
	select {
	case outcome := <-call.done:
		return Output{Content: outcome.text}, outcome.err
	case <-ctx.Done():
		return Output{}, ctx.Err()
	case <-timer.C:
		r.registry.mu.Lock()
		delete(host.pending, callID)
		r.registry.mu.Unlock()
		select {
		case outcome := <-call.done:
			return Output{Content: outcome.text}, outcome.err
		default:
			return Output{}, remoteTimeout(name, timeout)
		}
	}
}

func remoteTimeout(name string, timeout time.Duration) error {
	return fail("remote tool '%s' timed out after %.0fs", name, timeout.Seconds())
}
