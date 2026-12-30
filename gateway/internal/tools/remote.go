package tools

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"regexp"
	"slices"
	"strings"
	"sync"
	"time"
)

const DefaultRemoteTimeout = 1800 * time.Second

var ErrHostSuperseded = errors.New("tool host superseded by a newer connection")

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
	sequence uint64
	hostID   string // Fixed by the first valid catalog, even after another connection takes over.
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
	queued   *Declaration // Cleared when the sender takes ownership.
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
	registry      *Registry
	sequence      uint64
	clients       map[string]*Host
	routes        map[string]*Host
	oldestUnnamed uint64
	withdrawn     map[string]uint64
	timeout       func() time.Duration
}

func NewRemote(registry *Registry, timeout func() time.Duration) *Remote {
	return &Remote{
		registry: registry, timeout: timeout,
		clients: make(map[string]*Host), routes: make(map[string]*Host),
		withdrawn: make(map[string]uint64),
	}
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
	if r.clients[clientID] != nil {
		return nil, fmt.Errorf("client_id '%s' already in use", clientID)
	}
	ctx, stop := context.WithCancel(context.Background())
	r.sequence++
	if r.oldestUnnamed == 0 {
		r.oldestUnnamed = r.sequence
	}
	host := &Host{clientID: clientID, sequence: r.sequence, sender: sender, ctx: ctx, stop: stop, pending: make(map[string]*pendingCall)}
	r.clients[clientID] = host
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
	if r.clients[host.clientID] != host {
		return
	}
	for callID := range host.pending {
		settle(host, callID, remoteResult{kind: "remote_unavailable", err: fail("remote tool call aborted: %s", reason)})
	}
	delete(r.clients, host.clientID)
	r.retireUnnamed(host)
	if r.routes[host.hostID] == host {
		if r.oldestUnnamed != 0 && r.oldestUnnamed < host.sequence {
			r.withdrawn[host.hostID] = host.sequence
		}
		delete(r.routes, host.hostID)
		delete(r.registry.namespaces, host.hostID)
	}
	host.stop()
}

// Called under the registry lock after a connection chooses a name or leaves.
// Only earlier, still unnamed connections could claim a withdrawn route.
func (r *Remote) retireUnnamed(host *Host) {
	if host.sequence != r.oldestUnnamed {
		return
	}
	r.oldestUnnamed = 0
	for _, client := range r.clients {
		if client.hostID == "" && (r.oldestUnnamed == 0 || client.sequence < r.oldestUnnamed) {
			r.oldestUnnamed = client.sequence
		}
	}
	if len(r.withdrawn) == 0 {
		return
	}
	if r.oldestUnnamed == 0 {
		r.withdrawn = make(map[string]uint64)
		return
	}
	maps.DeleteFunc(r.withdrawn, func(_ string, sequence uint64) bool { return sequence <= r.oldestUnnamed })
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

// RegisterBatch uses the connection ID as the logical host name.
func (r *Remote) RegisterBatch(host *Host, specs []Spec) ([]string, error) {
	if host == nil {
		return nil, fmt.Errorf("no active WebSocket connection")
	}
	return r.RegisterHost(host, host.clientID, specs)
}

// RegisterHost publishes the full catalog and its route in one critical section.
// Only a refresh on the same connection may abort calls for removed tools.
func (r *Remote) RegisterHost(host *Host, hostID string, specs []Spec) ([]string, error) {
	if hostID == "" || hostID == DefaultNamespace || strings.TrimSpace(hostID) != hostID || strings.Contains(hostID, ".") {
		return nil, fmt.Errorf("invalid host_id %q", hostID)
	}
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
		binding, err := newBinding(hostID, spec, nil)
		if err != nil {
			return nil, err
		}
		name, expected := spec.Name, binding.declaration
		binding.handler = func(ctx context.Context, inv Invocation, args json.RawMessage) (Output, error) {
			return r.dispatch(ctx, &inv, hostID, name, &expected, args)
		}
		bindings = append(bindings, binding)
		refs = append(refs, binding.entry.Ref)
	}
	if len(duplicates) > 0 {
		slices.Sort(duplicates)
		for i, name := range duplicates {
			duplicates[i] = "'" + name + "'"
		}
		return nil, fmt.Errorf("duplicate tool names in request: [%s]", strings.Join(duplicates, ", "))
	}
	aborted, err := r.publish(host, hostID, bindings)
	if err != nil {
		return nil, err
	}
	if canceller, ok := host.sender.(CancelSender); ok && len(aborted) > 0 {
		host.sendMu.Lock()
		for _, callID := range aborted {
			canceller.CancelToolCall(callID)
		}
		host.sendMu.Unlock()
	}
	return refs, nil
}

func (r *Remote) publish(host *Host, hostID string, bindings []Binding) ([]string, error) {
	r.registry.mu.Lock()
	defer r.registry.mu.Unlock()
	if host == nil || r.clients[host.clientID] != host {
		return nil, fmt.Errorf("no active WebSocket connection")
	}
	if host.hostID != "" && host.hostID != hostID {
		return nil, fmt.Errorf("cannot change host_id on an active connection")
	}
	current := r.routes[hostID]
	if host.hostID == "" {
		// Read before retiring this connection, which may release the last record.
		newer := r.withdrawn[hostID] > host.sequence || current != nil && current.sequence > host.sequence
		host.hostID = hostID
		r.retireUnnamed(host)
		if newer {
			return nil, ErrHostSuperseded
		}
		delete(r.withdrawn, hostID)
		r.routes[hostID] = host
	} else if current != host {
		return nil, ErrHostSuperseded
	}
	r.registry.replaceLocked(hostID, bindings)
	var aborted []string
	for callID, call := range host.pending {
		binding, kept := r.registry.namespaces[hostID][call.tool]
		if kept && (call.queued == nil || matchesRemoteContract(binding, call.queued)) {
			continue
		}
		err := fail("remote tool call aborted: tool '%s' unavailable (removed or changed)", call.tool)
		settle(host, callID, remoteResult{kind: "remote_unavailable", err: err})
		if call.queued == nil {
			aborted = append(aborted, callID)
		}
	}
	return aborted, nil
}

// Resolution and dispatch can straddle a registration. Only an unchanged
// model name and input contract can use the new route.
func matchesRemoteContract(binding Binding, expected *Declaration) bool {
	actual := binding.declaration
	return actual.Name == expected.Name && bytes.Equal(actual.Parameters, expected.Parameters)
}

// Resolve accepts at most one result from the exact connection to which the
// request was sent. Late, duplicate and cross-connection replies return false.
func (r *Remote) Resolve(host *Host, callID string, reply RemoteReply) bool {
	if host == nil {
		return false
	}
	r.registry.mu.Lock()
	defer r.registry.mu.Unlock()
	if r.clients[host.clientID] != host {
		return false
	}
	call := host.pending[callID]
	if call == nil || call.ctx.Err() != nil || !time.Now().Before(call.deadline) {
		return false
	}
	return settle(host, callID, remoteResult{reply: reply})
}

func (r *Remote) dispatch(ctx context.Context, inv *Invocation, hostID, name string, expected *Declaration, args json.RawMessage) (Output, error) {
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
	call := &pendingCall{ctx: ctx, deadline: deadline, tool: name, queued: expected, done: make(chan remoteResult, 1)}
	r.registry.mu.Lock()
	host := r.routes[hostID]
	binding, live := r.registry.namespaces[hostID][name]
	unavailable := host == nil || !live || !matchesRemoteContract(binding, expected)
	if !unavailable {
		host.pending[callID] = call
	}
	r.registry.mu.Unlock()
	if unavailable {
		if ctx.Err() == nil {
			inv.recordError("remote_unavailable")
		}
		if host == nil {
			return Output{}, fail("Tool host is not available: %s", hostID)
		}
		if !live {
			return Output{}, fail("Tool is not available on host: %s.%s", hostID, name)
		}
		return Output{}, fail("Tool declaration changed: %s.%s", hostID, name)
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
	call.queued = nil
	r.registry.mu.Unlock()
	if !stillPending {
		host.sendMu.Unlock()
		// Drop or a catalog refresh can abort a queued call before dispatch.
		outcome := <-call.done
		if outcome.kind != "" {
			inv.recordError(outcome.kind)
		}
		return Output{}, outcome.err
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
