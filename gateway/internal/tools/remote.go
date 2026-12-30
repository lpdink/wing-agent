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
	"sync"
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

// CancelSender is implemented by transports that can queue a cancellation
// frame behind an already attempted call.
type CancelSender interface {
	CancelToolCall(callID string)
}

// Host identifies one attachment, even if the same client ID reconnects.
type Host struct {
	clientID string
	sender   Sender
	ctx      context.Context
	stop     context.CancelFunc
	pending  map[string]*pendingCall
	// sendMu orders Request enqueue against cancellation frames from removal/timeout.
	sendMu sync.Mutex
}

type pendingCall struct {
	ctx      context.Context
	deadline time.Time
	tool     string
	done     chan remoteResult
}

// RemoteReply carries untrusted image data until the owning invocation accepts it.
type RemoteReply struct {
	Result  string
	IsError bool
	Media   json.RawMessage
}

type remoteResult struct {
	kind  string
	reply RemoteReply
	err   error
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
	for callID := range host.pending {
		settle(host, callID, remoteResult{kind: "remote_unavailable", err: fail("remote tool call aborted: %s", reason)})
	}
	delete(r.hosts, host.clientID)
	delete(r.registry.namespaces, host.clientID)
	host.stop()
}

var llmNamePattern = regexp.MustCompile(`^[a-zA-Z0-9_-]{1,64}$`)

// ValidateRemoteSpec lets the HTTP adapter classify invalid specs before any
// lookup or attempted catalog mutation.
func ValidateRemoteSpec(spec Spec) error {
	if err := validateRemoteName(spec); err != nil {
		return err
	}
	_, err := spec.declaration()
	return err
}

func validateRemoteName(spec Spec) error {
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
	return nil
}

// RegisterBatch atomically replaces the connection's full catalog. Removed
// tools abort their in-flight calls, and an invalid batch leaves the previous
// catalog untouched.
func (r *Remote) RegisterBatch(host *Host, specs []Spec) ([]string, error) {
	if host == nil {
		return nil, fmt.Errorf("no active WebSocket connection")
	}
	clientID := host.clientID
	bindings := make([]Binding, 0, len(specs))
	refs := make([]string, 0, len(specs))
	seen := make(map[string]int, len(specs))
	var duplicates []string
	for _, spec := range specs {
		if err := validateRemoteName(spec); err != nil {
			return nil, err
		}
		seen[spec.Name]++
		if seen[spec.Name] == 2 {
			duplicates = append(duplicates, spec.Name)
		}
		binding, err := newBinding(clientID, spec, func(ctx context.Context, inv Invocation, args json.RawMessage) (Output, error) {
			return r.dispatch(ctx, &inv, clientID, spec.Name, args)
		})
		if err != nil {
			return nil, err
		}
		bindings = append(bindings, binding)
		refs = append(refs, binding.entry.Ref)
	}
	r.registry.mu.Lock()
	if r.hosts[clientID] != host {
		r.registry.mu.Unlock()
		return nil, fmt.Errorf("client '%s' has no active WebSocket connection", clientID)
	}
	if len(duplicates) > 0 {
		r.registry.mu.Unlock()
		slices.Sort(duplicates)
		for i, name := range duplicates {
			duplicates[i] = "'" + name + "'"
		}
		return nil, fmt.Errorf("duplicate tool names in request: [%s]", strings.Join(duplicates, ", "))
	}
	names := make(map[string]struct{}, len(bindings))
	for _, binding := range bindings {
		names[binding.entry.Name] = struct{}{}
	}
	var aborted []string
	for callID, call := range host.pending {
		if _, kept := names[call.tool]; !kept {
			if settle(host, callID, remoteResult{kind: "remote_unavailable", err: fail("remote tool call aborted: tool '%s' unavailable (MCP disconnected or removed)", call.tool)}) {
				aborted = append(aborted, callID)
			}
		}
	}
	r.registry.replaceLocked(clientID, bindings)
	r.registry.mu.Unlock()
	if canceller, ok := host.sender.(CancelSender); ok && len(aborted) > 0 {
		host.sendMu.Lock()
		for _, callID := range aborted {
			canceller.CancelToolCall(callID)
		}
		host.sendMu.Unlock()
	}
	return refs, nil
}

// Resolve accepts at most one result from the exact connection to which the
// request was sent. Late, duplicate and cross-connection replies return false.
func (r *Remote) Resolve(host *Host, callID string, reply RemoteReply) bool {
	if host == nil {
		return false
	}
	r.registry.mu.Lock()
	defer r.registry.mu.Unlock()
	if r.hosts[host.clientID] != host {
		return false
	}
	call := host.pending[callID]
	if call == nil || call.ctx.Err() != nil || !time.Now().Before(call.deadline) {
		return false
	}
	return settle(host, callID, remoteResult{reply: reply})
}

func (r *Remote) dispatch(ctx context.Context, inv *Invocation, clientID, name string, args json.RawMessage) (Output, error) {
	timeout := DefaultRemoteTimeout
	if r.timeout != nil {
		timeout = r.timeout()
	}
	budget, stopBudget := context.WithTimeout(ctx, timeout)
	defer stopBudget()
	var idBytes [16]byte
	_, _ = rand.Read(idBytes[:])
	callID := hex.EncodeToString(idBytes[:])
	deadline, _ := budget.Deadline()
	call := &pendingCall{ctx: ctx, deadline: deadline, tool: name, done: make(chan remoteResult, 1)}
	r.registry.mu.Lock()
	host := r.hosts[clientID]
	_, live := r.registry.namespaces[clientID][name]
	unavailable := host == nil || !live
	if !unavailable {
		host.pending[callID] = call
	}
	r.registry.mu.Unlock()
	if unavailable {
		if ctx.Err() == nil {
			inv.recordError("remote_unavailable")
		}
		if host == nil {
			return Output{}, fail("remote tool '%s' unavailable: client '%s' is not connected", name, clientID)
		}
		return Output{}, fail("remote tool '%s' unavailable: tool is not registered for client '%s'", name, clientID)
	}

	sendCtx, cancelSend := context.WithCancel(budget)
	defer cancelSend()
	stopOnDrop := context.AfterFunc(host.ctx, cancelSend)
	defer stopOnDrop()
	if host.ctx.Err() != nil {
		cancelSend()
	}
	host.sendMu.Lock()
	r.registry.mu.Lock()
	stillPending := host.pending[callID] == call
	r.registry.mu.Unlock()
	if !stillPending {
		host.sendMu.Unlock()
		outcome := <-call.done
		if outcome.kind != "" {
			inv.recordError(outcome.kind)
		}
		if outcome.err != nil {
			return Output{}, outcome.err
		}
		return Output{}, fail("remote tool '%s' aborted before dispatch", name)
	}
	err := sendCtx.Err()
	attempted := err == nil
	if attempted {
		err = host.sender.SendToolCall(sendCtx, RemoteRequest{CallID: callID, Name: name, Arguments: args})
	}
	host.sendMu.Unlock()
	canceller, canCancel := host.sender.(CancelSender)
	finish := func(err error) {
		outcome := remoteFailure(ctx, deadline, timeout, name, err)
		if r.finish(host, callID, outcome) && attempted && canCancel && host.ctx.Err() == nil {
			host.sendMu.Lock()
			canceller.CancelToolCall(callID)
			host.sendMu.Unlock()
		}
	}
	if err != nil || budget.Err() != nil {
		finish(err)
	}
	var outcome remoteResult
	select {
	case outcome = <-call.done:
	case <-budget.Done():
		finish(nil)
		outcome = <-call.done
	}
	// A reply or disconnect can win settlement even when the send returned an error.
	if outcome.kind != "" {
		inv.recordError(outcome.kind)
	}
	if outcome.err != nil {
		return Output{}, outcome.err
	}
	reply := outcome.reply
	out := Output{Content: reply.Result}
	if len(reply.Media) != 0 {
		out.Media, err = remoteImages(budget, inv, reply.Media)
		if budget.Err() != nil {
			failure := remoteFailure(ctx, deadline, timeout, name, nil)
			if failure.kind != "" {
				inv.recordError(failure.kind)
			}
			return Output{}, failure.err
		}
		if err != nil {
			return Output{}, err
		}
	}
	if reply.IsError {
		if reply.Result == "" {
			reply.Result = "remote tool error"
		}
		return out, ToolError(reply.Result)
	}
	return out, nil
}

func (r *Remote) finish(host *Host, id string, outcome remoteResult) bool {
	r.registry.mu.Lock()
	defer r.registry.mu.Unlock()
	return settle(host, id, outcome)
}

// settle is called with the registry lock held. A buffered result lets the
// winner publish and release the lock even while the call is still sending.
func settle(host *Host, id string, outcome remoteResult) bool {
	call := host.pending[id]
	if call == nil {
		return false
	}
	delete(host.pending, id)
	call.done <- outcome
	return true
}

func remoteFailure(ctx context.Context, deadline time.Time, timeout time.Duration, name string, sendErr error) remoteResult {
	if err := ctx.Err(); err != nil {
		return remoteResult{err: err}
	}
	if !time.Now().Before(deadline) {
		return remoteResult{kind: "remote_timeout", err: fail("remote tool '%s' timed out after %.0fs", name, timeout.Seconds())}
	}
	return remoteResult{kind: "remote_send_failed", err: fail("remote tool '%s' failed to dispatch: connection error: %v", name, sendErr)}
}
