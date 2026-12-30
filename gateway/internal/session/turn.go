package session

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

var errCommitInFlight = errors.New("a history append is still in flight")

// Turn belongs to one execution. Its methods reenter the session owner to
// validate the execution identity and publish state transitions.
type Turn struct {
	session           *Session
	context           context.Context
	inputs            []Input
	cancel            context.CancelFunc
	settled           chan struct{}
	RequestID         string
	compactionApplied bool            // owned by the session actor
	preparedCompact   *CompactRequest // owned by the session actor
}

// SessionID is the canonical, loaded session ID.
func (t *Turn) SessionID() string { return t.session.id }

// History reads the active message window for the next provider call.
func (t *Turn) History(ctx context.Context) ([]conversation.Message, error) {
	return invoke(ctx, t.session, func(st *state) ([]conversation.Message, error) {
		if st.active != t {
			return nil, ErrStaleTurn
		}
		return st.chain.Window(), nil
	})
}

// ReportContextStats publishes metrics for the actor's confirmed chain. An
// interrupted turn may report its settled partial commit with WithoutCancel.
func (t *Turn) ReportContextStats(ctx context.Context) error {
	return t.update(ctx, func(st *state) error {
		st.publish(t.event("context_stats", st.contextStatsFields()))
		return nil
	})
}

func (st *state) contextStatsFields() map[string]any {
	stats := st.chain.ContextStats()
	window := int64(0)
	if st.managed != nil && st.managed.binding.limits != nil {
		window = st.managed.binding.limits.WindowTokens
	}
	return map[string]any{
		"message_count": stats.MessageCount, "total_tokens": stats.Tokens,
		"context_window_tokens": window, "system_prompt_parts": []string{},
	}
}

// CommitInput commits the input reserved when the turn began.
func (t *Turn) CommitInput(ctx context.Context) error {
	return t.commitInputs(ctx, t.inputs, true)
}

// Steer takes input waiting at a tool-batch boundary and appends it to the
// same turn. A failed append with no durable effects restores the batch.
func (t *Turn) Steer(ctx context.Context) (bool, error) {
	batch, err := invoke(ctx, t.session, func(st *state) ([]Input, error) {
		if st.active != t {
			return nil, ErrStaleTurn
		}
		if len(st.inbox.preparing) != 0 || st.writeDone != nil {
			return nil, errCommitInFlight
		}
		// An interrupted turn stays active while new inputs queue for its successor.
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if err := t.context.Err(); err != nil {
			return nil, err
		}
		return st.inbox.beginBatch(), nil
	})
	if err != nil || len(batch) == 0 {
		return false, err
	}
	if err := t.commitInputs(ctx, batch, false); err != nil {
		return false, err
	}
	return true, nil
}

// InputCommit identifies the single durable node for all inputs in a batch.
type InputCommit struct {
	Message    conversation.Message
	RequestIDs []string
}

func (t *Turn) commitInputs(ctx context.Context, batch []Input, start bool) error {
	messages := []conversation.Message{mergeInput(batch)}
	committed := func(st *state, tip string, appliedCompact bool) {
		ids := st.inbox.commit()
		node, _ := st.chain.Find(tip)
		events := []Event{t.event("user_message_committed", InputCommit{Message: *node.Message, RequestIDs: ids})}
		for _, input := range batch {
			events = append(events, t.event("user_message_accepted", input))
		}
		if start {
			events = append(events, t.event("turn_started", nil))
		}
		// The append has settled. Confirm its lifecycle records together but
		// leave refresh after acceptance and before the turn-started event.
		events = st.preparePublication(events)
		for _, event := range events[:len(batch)+1] {
			st.publishPrepared(event)
		}
		if appliedCompact {
			t.compactionApplied = true
			st.appliedPending(t.RequestID)
		}
		if start {
			st.publishPrepared(events[len(events)-1])
		}
	}
	failed := func(st *state, err error) {
		if !start && !errors.Is(err, ErrUncertainHistory) && ctx.Err() == nil {
			st.inbox.restoreBatch()
		}
	}
	return t.append(ctx, messages, true, committed, failed)
}

// Commit appends assistant and tool messages together in model call order.
func (t *Turn) Commit(ctx context.Context, messages []conversation.Message) error {
	if len(messages) == 0 {
		return nil
	}
	return t.append(ctx, slices.Clone(messages), false, func(st *state, _ string, _ bool) { st.clearUncommitted() }, nil)
}

func (t *Turn) append(
	ctx context.Context,
	messages []conversation.Message,
	input bool,
	committed func(*state, string, bool),
	failed func(*state, error),
) error {
	var plan conversation.HistoryPlan
	var pending *conversation.PendingCompact
	var installed bool
	err := t.update(ctx, func(st *state) error {
		if st.writeDone != nil {
			return errCommitInFlight
		}
		if err := ctx.Err(); err != nil {
			return err
		}
		if input && st.managed != nil {
			if st.managed.metadata.Workspace != nil {
				messages[0].Workspace = nonempty(st.managed.binding.workspace)
			}
			// The first input itself creates context. Capture newly available template
			// declarations before that boundary, including after a root rewind.
			w := st.managed.binding.window
			if len(w.Selected) > len(w.Catalog) || st.pendingCompact != nil {
				if err := st.refreshTools(); err != nil {
					return err
				}
			}
		}
		nodes := make([]conversation.Node, 0, len(messages))
		for index := range messages {
			nodes = append(nodes, conversation.Node{Message: &messages[index]})
		}
		var err error
		now := stamp(time.Now())
		if input && st.managed != nil && st.compactDecision(&messages[0]).ApplyPending {
			pending = st.pendingCompact
			plan, err = st.chain.PlanPendingCompact(*pending, &messages[0], messageID, now)
		} else {
			plan, err = st.chain.PlanAppend(nodes, messageID, now)
		}
		if err != nil {
			return err
		}
		if pending != nil {
			installed, err = st.commitBuiltinUpgrade(plan)
			if err != nil {
				failed(st, err)
				return err
			}
			if installed {
				committed(st, plan.Tip(), true)
				return nil
			}
		}
		if t.session.managed == nil {
			records, err := plan.Records()
			if err != nil {
				return err
			}
			for index, record := range records {
				node, err := conversation.DecodeNode(record)
				if err != nil {
					return err
				}
				messages[index] = *node.Message
			}
		}
		st.writeDone = make(chan struct{})
		return nil
	})
	if err != nil || installed {
		return err
	}

	// An authorized append must report its actual durability, including when
	// the model request was canceled while the filesystem write was running.
	settlement := context.WithoutCancel(ctx)
	var appendErr error
	if t.session.managed != nil {
		appendErr = appendPlan(t.session.managed.log, plan)
	} else {
		appendErr = t.session.journal.Append(settlement, messages)
	}
	return t.update(settlement, func(st *state) error {
		close(st.writeDone)
		st.writeDone = nil
		if appendErr == nil {
			appendErr = st.installHistory(plan)
		}
		deferred := st.deferred
		st.deferred = nil
		st.publish(deferred...)
		if appendErr != nil {
			if failed != nil {
				failed(st, appendErr)
			}
			return appendErr
		}
		committed(st, plan.Tip(), pending != nil)
		return nil
	})
}

// Emit publishes a live turn event, rejecting frames from stale executions.
func (t *Turn) Emit(ctx context.Context, kind string, data any) error {
	return t.update(ctx, func(st *state) error {
		event := t.event(kind, data)
		switch kind {
		case "tool_execution_timing":
			st.observeToolTiming(event)
		case "tool_call_result":
			var id string
			if json.Unmarshal(event.Wire()["tool_call_id"], &id) == nil {
				delete(st.toolTimings, id)
			}
		}
		return st.publishRequired(event)
	})
}

// PendingTool is a provider tool call whose argument stream is still open.
type PendingTool struct {
	ID           string `json:"tool_call_id"`
	Name         string `json:"tool_name"`
	ArgsFragment string `json:"args_fragment"`
}

// ToolTiming is the last timing sample for a tool in the uncommitted batch.
type ToolTiming struct {
	ElapsedMS      int64    `json:"elapsed_ms"`
	Running        bool     `json:"running"`
	TimeoutSeconds *float64 `json:"timeout_secs"`
}

func (st *state) observeToolTiming(event Event) {
	wire := event.Wire()
	var id string
	var timing ToolTiming
	if json.Unmarshal(wire["tool_call_id"], &id) == nil && json.Unmarshal(wire["timing"], &timing) == nil {
		if st.toolTimings == nil {
			st.toolTimings = make(map[string]ToolTiming)
		}
		st.toolTimings[id] = timing
	}
}

// EmitBlocks updates the assistant snapshot and emits delta events together.
func (t *Turn) EmitBlocks(ctx context.Context, blocks []conversation.Block, events ...Event) error {
	return t.PublishStream(ctx, blocks, nil, events...)
}

// PublishStream commits a single cut of the assistant and in-flight tool stream.
func (t *Turn) PublishStream(ctx context.Context, blocks []conversation.Block, pending []PendingTool, events ...Event) error {
	return t.update(ctx, func(st *state) error {
		if err := ctx.Err(); err != nil {
			return err
		}
		if err := t.context.Err(); err != nil {
			return err
		}
		if len(blocks) == 0 && len(pending) == 0 {
			st.clearUncommitted()
		}
		st.uncommitted = slices.Clone(blocks)
		st.uncommittedTools = slices.Clone(pending)
		for index := range events {
			events[index].SessionID = t.SessionID()
			events[index].RequestID = t.RequestID
		}
		st.publish(events...)
		return nil
	})
}

func (t *Turn) update(ctx context.Context, edit func(*state) error) error {
	return change(ctx, t.session, func(st *state) error {
		if st.active != t {
			return ErrStaleTurn
		}
		return edit(st)
	})
}

func (t *Turn) event(kind string, data any) Event {
	return Event{Type: kind, SessionID: t.session.id, RequestID: t.RequestID, Data: data}
}
