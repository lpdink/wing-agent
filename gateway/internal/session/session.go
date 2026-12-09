// Package session owns input admission, turn lifetime, and the order of history
// commits and client-visible events for each loaded conversation.
package session

import (
	"context"
	"crypto/rand"
	"errors"
	"fmt"
	"slices"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

var (
	ErrClosed           = errors.New("session is closed")
	ErrStaleTurn        = errors.New("turn is no longer active")
	ErrUncertainHistory = errors.New("history write outcome unknown")
)

// Event is a session fact, projected onto the public protocol by the caller.
// Payloads are immutable from publication onward.
type Event struct {
	Type      string
	SessionID string
	RequestID string
	Data      any
}

// Send enqueues a batch of events without waiting for network I/O. False means
// the subscriber has closed or no longer has room for an event batch.
type Send func(...Event) bool

// Journal appends one ordered batch. ErrUncertainHistory indicates that some
// bytes might have reached storage while the prior readable prefix still holds.
type Journal interface {
	Append(context.Context, []conversation.Message) error
}

// Snapshot represents one coherent point in the session's commit sequence.
type Snapshot struct {
	ID              string
	Messages        []conversation.Message
	Pending         []Input
	Uncommitted     []conversation.Block
	Questions       []Question
	Status          string
	TurnStartedAt   *time.Time
	SubscriberCount int
}

// Result describes one completed turn.
type Result struct {
	Text    string
	Rounds  int
	Usage   conversation.Usage
	Subtype string
	Err     error
}

// RunTurn executes one turn with the input batch already reserved by the owner.
// It returns only once its provider and tool work has settled.
type RunTurn func(context.Context, *Turn) Result

type operation func(*state)

// Session owns the command channel for one loaded session ID.
type Session struct {
	id         string
	root       context.Context
	journal    Journal
	run        RunTurn
	operations chan operation
	done       chan struct{}
}

type state struct {
	inbox       inbox
	messages    []conversation.Message
	watchers    map[string]Send
	active      *Turn
	questions   map[string]*pendingQuestion
	uncommitted []conversation.Block
	interrupted [][]string
	startedAt   *time.Time
	writing     bool
	closing     bool
}

// New starts the state owner. History is the already recovered active chain.
func New(ctx context.Context, id string, journal Journal, history []conversation.Message, run RunTurn) *Session {
	s := &Session{
		id: id, root: ctx, journal: journal, run: run,
		operations: make(chan operation), done: make(chan struct{}),
	}
	go s.loop(state{
		inbox: newInbox(), messages: slices.Clone(history),
		watchers: make(map[string]Send), questions: make(map[string]*pendingQuestion),
	})
	return s
}

func (s *Session) loop(st state) {
	defer close(s.done)
	canceled := s.root.Done()
	for {
		select {
		case command := <-s.operations:
			command(&st)
		case <-canceled:
			canceled = nil
			st.close()
		}
		if st.closing && st.active == nil {
			return
		}
		if !st.closing && st.active == nil && len(st.inbox.queued) != 0 {
			s.startTurn(&st)
		}
	}
}

func (st *state) close() {
	st.closing = true
	st.inbox.discardQueue()
	st.interruptQuestions()
	if st.active != nil {
		st.active.cancel()
	}
}

func invoke[T any](ctx context.Context, s *Session, apply func(*state) (T, error)) (T, error) {
	type reply struct {
		value T
		err   error
	}
	var zero T
	result := make(chan reply, 1)
	select {
	case s.operations <- func(st *state) {
		value, err := apply(st)
		result <- reply{value, err}
	}:
	case <-ctx.Done():
		return zero, ctx.Err()
	case <-s.done:
		return zero, ErrClosed
	}
	// The owner has accepted the operation. Return its authoritative outcome
	// even if the caller loses the connection while the change is applied.
	outcome := <-result
	return outcome.value, outcome.err
}

func change(ctx context.Context, s *Session, apply func(*state) error) error {
	_, err := invoke(ctx, s, func(st *state) (struct{}, error) { return struct{}{}, apply(st) })
	return err
}

// Post reserves an input or delivers a directed answer to a live waiter.
func (s *Session) Post(ctx context.Context, in Input) error {
	return change(ctx, s, func(st *state) error {
		if st.closing {
			return ErrClosed
		}
		if in.ToolCallID != "" {
			if err := st.inbox.checkID(in.RequestID); err != nil {
				return err
			}
			return st.answer(s.id, in)
		}
		if err := st.inbox.enqueue(in); err != nil {
			return err
		}
		st.publish(Event{Type: "delivered", SessionID: s.id, RequestID: in.RequestID})
		st.publish(Event{Type: "user_message_queued", SessionID: s.id, RequestID: in.RequestID, Data: in})
		return nil
	})
}

// Attach sends the initial snapshot before registering the same sink for live
// events. prepare must enqueue its frames without blocking on a network write.
func (s *Session) Attach(ctx context.Context, key string, prepare func(Snapshot) bool, send Send) error {
	return change(ctx, s, func(st *state) error {
		if st.closing {
			return ErrClosed
		}
		if !prepare(st.snapshot(s.id)) {
			return ErrClosed
		}
		st.watchers[key] = send
		return nil
	})
}

// Detach removes one subscriber while leaving the turn lifetime intact.
func (s *Session) Detach(ctx context.Context, key string) error {
	return change(ctx, s, func(st *state) error {
		delete(st.watchers, key)
		return nil
	})
}

func (st *state) publish(events ...Event) {
	for key, send := range st.watchers {
		if !send(events...) {
			delete(st.watchers, key)
		}
	}
}

// Snapshot returns the last confirmed history and any in-flight state.
func (s *Session) Snapshot(ctx context.Context) (Snapshot, error) {
	return invoke(ctx, s, func(st *state) (Snapshot, error) { return st.snapshot(s.id), nil })
}

func (st *state) snapshot(id string) Snapshot {
	status := "idle"
	if len(st.questions) != 0 {
		status = "waiting"
	} else if st.active != nil {
		status = "working"
	}
	questions := make([]Question, 0, len(st.questions))
	for _, waiting := range st.questions {
		questions = append(questions, waiting.question)
	}
	slices.SortFunc(questions, func(a, b Question) int { return a.CreatedAt.Compare(b.CreatedAt) })
	return Snapshot{
		ID: id, Messages: slices.Clone(st.messages), Pending: st.inbox.pending(),
		Uncommitted: slices.Clone(st.uncommitted), Questions: questions, Status: status,
		TurnStartedAt: st.startedAt, SubscriberCount: len(st.watchers),
	}
}

// Interrupt cancels the turn and drops the input present at admission. Inputs
// posted while the turn settles can still start a successor turn.
func (s *Session) Interrupt(ctx context.Context) error {
	settled, err := invoke(ctx, s, func(st *state) (<-chan struct{}, error) {
		ids := st.inbox.discardQueue()
		if st.active == nil {
			st.publish(Event{Type: "interrupted", SessionID: s.id, Data: ids})
			return nil, nil
		}
		st.interrupted = append(st.interrupted, ids)
		st.interruptQuestions()
		st.active.cancel()
		return st.active.settled, nil
	})
	if err != nil || settled == nil {
		return err
	}
	select {
	case <-settled:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// Close waits for outstanding work to settle and stops the owner.
func (s *Session) Close(ctx context.Context) error {
	err := change(ctx, s, func(st *state) error { st.close(); return nil })
	if err != nil && !errors.Is(err, ErrClosed) {
		return err
	}
	select {
	case <-s.done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (s *Session) startTurn(st *state) {
	batch := st.inbox.beginBatch()
	ctx, cancel := context.WithCancel(s.root)
	t := &Turn{session: s, inputs: batch, RequestID: batch[0].RequestID, cancel: cancel, settled: make(chan struct{})}
	st.active = t
	go func() {
		result := s.run(ctx, t)
		canceled := ctx.Err() != nil
		cancel()
		_ = change(context.Background(), s, func(st *state) error {
			st.finish(t, result, canceled)
			return nil
		})
	}()
}

func (st *state) finish(t *Turn, result Result, canceled bool) {
	preparing := st.inbox.discardBatch()
	st.active = nil
	st.startedAt = nil
	st.uncommitted = nil
	if len(preparing) != 0 && !errors.Is(result.Err, ErrUncertainHistory) {
		st.publish(t.event("user_messages_dropped", preparing))
	}
	if canceled || len(st.interrupted) != 0 {
		for index, ids := range st.interrupted {
			if index == 0 {
				ids = append(preparing, ids...)
			}
			st.publish(t.event("interrupted", ids))
		}
	} else {
		st.publish(t.event("turn_result", result))
		if result.Err != nil {
			st.publish(t.event("error", result.Err.Error()))
		}
		st.publish(t.event("done", result))
		if errors.Is(result.Err, ErrUncertainHistory) {
			st.publish(t.event("session_history_refreshed", st.snapshot(t.session.id)))
		}
	}
	st.interrupted = nil
	close(t.settled)
}

func messageID() string {
	var bytes [16]byte
	rand.Read(bytes[:])
	bytes[6] = bytes[6]&0x0f | 0x40
	bytes[8] = bytes[8]&0x3f | 0x80
	return fmt.Sprintf("%x-%x-%x-%x-%x", bytes[:4], bytes[4:6], bytes[6:8], bytes[8:10], bytes[10:])
}
