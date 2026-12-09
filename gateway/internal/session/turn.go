package session

import (
	"context"
	"errors"
	"slices"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

var errCommitInFlight = errors.New("a history append is still in flight")

// Turn belongs to one execution. Its methods reenter the session owner to
// validate the execution identity and publish state transitions.
type Turn struct {
	session   *Session
	inputs    []Input
	cancel    context.CancelFunc
	settled   chan struct{}
	RequestID string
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
		if len(st.inbox.preparing) != 0 || st.writing {
			return nil, errCommitInFlight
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
	committed := func(st *state, tip string) {
		ids := st.inbox.commit()
		node, _ := st.chain.Find(tip)
		st.publish(t.event("user_message_committed", InputCommit{Message: *node.Message, RequestIDs: ids}))
		for _, input := range batch {
			st.publish(t.event("user_message_accepted", input))
		}
		if start {
			now := time.Now()
			st.startedAt = &now
			st.publish(t.event("turn_started", nil))
		}
	}
	failed := func(st *state, err error) {
		if !start && !errors.Is(err, ErrUncertainHistory) && ctx.Err() == nil {
			st.inbox.restoreBatch()
		}
	}
	return t.append(ctx, messages, committed, failed)
}

// Commit appends assistant and tool messages together in model call order.
func (t *Turn) Commit(ctx context.Context, messages []conversation.Message) error {
	if len(messages) == 0 {
		return nil
	}
	return t.append(ctx, slices.Clone(messages), func(st *state, _ string) { st.uncommitted = nil }, nil)
}

func (t *Turn) append(
	ctx context.Context,
	messages []conversation.Message,
	committed func(*state, string),
	failed func(*state, error),
) error {
	var plan conversation.HistoryPlan
	err := t.update(ctx, func(st *state) error {
		if st.writing {
			return errCommitInFlight
		}
		if err := ctx.Err(); err != nil {
			return err
		}
		nodes := make([]conversation.Node, 0, len(messages))
		for index := range messages {
			nodes = append(nodes, conversation.Node{Message: &messages[index]})
		}
		var err error
		plan, err = st.chain.PlanAppend(nodes, messageID, stamp(time.Now()))
		if err != nil {
			return err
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
		st.writing = true
		return nil
	})
	if err != nil {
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
		st.writing = false
		if appendErr == nil {
			appendErr = st.chain.Apply(plan)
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
		committed(st, plan.Tip())
		return nil
	})
}

// Emit publishes a live turn event, rejecting frames from stale executions.
func (t *Turn) Emit(ctx context.Context, kind string, data any) error {
	return t.update(ctx, func(st *state) error { st.publish(t.event(kind, data)); return nil })
}

// EmitBlocks updates the snapshot and emits delta events in the same operation.
func (t *Turn) EmitBlocks(ctx context.Context, blocks []conversation.Block, events ...Event) error {
	return t.update(ctx, func(st *state) error {
		st.uncommitted = slices.Clone(blocks)
		for index := range events {
			events[index].SessionID = t.session.id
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
