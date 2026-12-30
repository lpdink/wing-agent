// Package session owns input admission, turn lifetime, and the order of history
// commits and client-visible events for each loaded conversation.
package session

import (
	"context"
	"crypto/rand"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"slices"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

var (
	ErrClosed           = errors.New("session is closed")
	ErrStaleTurn        = errors.New("turn is no longer active")
	ErrUncertainHistory = errors.New("history write outcome unknown")
)

// Event is a session fact, projected onto the public protocol by the caller.
// Payloads are immutable from publication onward.
type Event struct {
	Type         string
	UUID         string
	CreatedAt    string
	WillRunAgain bool
	wire         conversation.RawRecord
	SessionID    string
	RequestID    string
	Data         any
}

// Send enqueues a batch of events without waiting for network I/O. False means
// the subscriber has closed or no longer has room for an event batch.
type Send func(...Event) bool

type watcher struct {
	send Send
	done <-chan struct{}
	stop func() bool
}

// Journal appends one ordered batch. ErrUncertainHistory indicates that some
// bytes might have reached storage while the prior readable prefix still holds.
type Journal interface {
	Append(context.Context, []conversation.Message) error
}

type Status struct {
	SessionID       string  `json:"session_id"`
	Status          string  `json:"status"`
	LastTurnEnd     *string `json:"last_turn_end"`
	LastTurnSubtype *string `json:"last_turn_subtype"`
}

// Snapshot represents one coherent point in the session's commit sequence.
type Snapshot struct {
	ID               string
	Messages         []conversation.Message
	Pending          []Input
	Uncommitted      []conversation.Block
	UncommittedTools []PendingTool
	ToolTimings      map[string]ToolTiming
	Questions        []Question
	Status           string
	TurnStartedAt    *time.Time
	Metadata         storage.Metadata
	Execution        Execution
	ToolNames        []string
	SelectedTools    []string
	toolConflict     string
	Replay           []conversation.ReplayMessage
	Events           []conversation.RawRecord
	Stats            conversation.ContextStats
	Backend          string
	Skills           []string
	SkillsInfo       string
	Rules            []string
	Draft            *string
}

// Result describes one completed turn.
type Result struct {
	Text       string
	Rounds     int
	Usage      conversation.Usage
	Subtype    string
	Err        error
	DurationMS int64
	Errors     []string
}

// RunTurn executes one turn with the input batch already reserved by the owner.
// It returns only once its provider and tool work has settled.
type RunTurn func(context.Context, *Turn) Result

type operation func(*state)

// Session owns the command channel for one loaded session ID.
type Session struct {
	id         string
	root       context.Context
	stop       context.CancelFunc
	journal    Journal
	managed    *managedSession
	run        RunTurn
	operations chan operation
	done       chan struct{}
}

type state struct {
	writeDone                chan struct{}
	lastActive               time.Time
	replacing                chan struct{}
	background               *compactOperation
	pendingCompact           *conversation.PendingCompact
	compactionFailureNoticed bool
	inbox                    inbox
	chain                    *conversation.Chain
	managed                  *managedSession
	deferred                 []Event
	lastUsageFlush           time.Time
	usageDirty               bool
	compact                  *compactOperation
	watchers                 map[string]*watcher
	asides                   map[string]asideFlight
	dream                    dreamState
	active                   *Turn
	questions                map[string]*pendingQuestion
	uncommitted              []conversation.Block
	uncommittedTools         []PendingTool
	toolTimings              map[string]ToolTiming
	interrupted              [][]string
	startedAt                *time.Time
	closing                  bool
}

// New starts the state owner. History is the already recovered active chain.
func New(ctx context.Context, id string, journal Journal, history []conversation.Message, run RunTurn) *Session {
	nodes := make([]conversation.Node, 0, len(history))
	for _, message := range history {
		nodes = append(nodes, conversation.Node{Message: &message})
	}
	return startOwner(ctx, id, journal, conversation.NewChain(nodes), run, nil, pendingPlan{})
}

func startOwner(ctx context.Context, id string, journal Journal, chain *conversation.Chain, run RunTurn, managed *managedSession, pending pendingPlan) *Session {
	root, stop := context.WithCancel(ctx)
	s := &Session{id: id, root: root, stop: stop, journal: journal, managed: managed, run: run, operations: make(chan operation), done: make(chan struct{})}
	initial := state{inbox: newInbox(), chain: chain, managed: managed, watchers: make(map[string]*watcher), questions: make(map[string]*pendingQuestion), lastUsageFlush: time.Now(), lastActive: time.Now()}
	if managed != nil {
		initial.applyPendingPlan(pending)
	}
	go s.loop(initial)
	return s
}

func (s *Session) loop(st state) {
	defer close(s.done)
	defer s.stop()
	defer func() {
		for key := range st.watchers {
			st.removeWatcher(key)
		}
	}()
	canceled := s.root.Done()
	for {
		select {
		case command := <-s.operations:
			command(&st)
		case <-st.dreamTick():
			s.startDream(&st)
		case <-canceled:
			canceled = nil
			st.close()
		}
		if !st.closing && s.root.Err() != nil {
			canceled = nil
			st.close()
		}
		if st.closing && st.active == nil && st.compact == nil && st.background == nil && len(st.asides) == 0 && st.dream.flight == nil {
			st.flush()
			if st.managed != nil && st.managed.log != nil {
				st.managed.log.Seal()
			}
			return
		}
		if !st.closing && st.replacing == nil && st.active == nil && st.compact == nil && len(st.inbox.queued) != 0 {
			s.startTurn(&st)
		}
		st.scheduleDream()
	}
}

func (st *state) close() {
	st.closing = true
	if st.compact != nil {
		st.compact.cancel()
	}
	st.cancelBackground()
	st.cancelAsides()
	st.invalidateDream()
	st.inbox.discardQueue()
	st.interruptQuestions()
	if st.active != nil {
		st.clearUncommitted()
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
	if in.Sender == "" {
		in.Sender = conversation.SenderUser
		if in.OriginSessionID != "" {
			in.Sender = conversation.SenderAgent
		}
	} else if !in.Sender.Valid() {
		return invalidf("invalid message sender: %q", in.Sender)
	}
	return change(ctx, s, func(st *state) error {
		if err := st.inbox.checkID(in.RequestID); err != nil {
			return err
		}
		if st.managed != nil {
			if err := st.validateMedia(in.Media); err != nil {
				return err
			}
		}
		directed := in.ToolCallID != "" || in.Directed
		waiting := st.questions[in.ToolCallID]
		if directed && waiting == nil {
			return ErrInactiveAsk
		}
		if st.managed != nil {
			if expand := st.managed.service.options.ExpandInput; expand != nil {
				content, err := expand(in.Content)
				if err != nil {
					return err
				}
				in.Content = content
			}
		}
		if !directed && in.Content == "" && len(in.Media) == 0 {
			return ErrEmptyInput
		}
		if !utf8.ValidString(in.Content) {
			return invalidf("message content must be UTF-8 encodable (lone surrogates are not valid UTF-8)")
		}
		if st.closing {
			return ErrClosed
		}
		if st.replacing != nil {
			return ErrBusy
		}
		if s.run == nil {
			return ErrUnsupported
		}
		// Delivery acknowledges validation, before the metadata and history writes.
		st.publish(Event{Type: "delivered", SessionID: s.id, RequestID: in.RequestID})
		if st.managed != nil {
			meta := st.managed.metadata
			if !directed && meta.SessionName == nil && in.Sender.UserText() {
				meta.SessionName = storage.TitleLine(in.Content)
			}
			meta.LastInteraction = ptr(stamp(time.Now()))
			if err := st.saveMetadata(meta); err != nil {
				return err
			}
			st.changed()
		}
		if directed {
			st.answer(waiting, in)
			return nil
		}
		if err := st.inbox.enqueue(in); err != nil {
			return err
		}

		st.publish(Event{Type: "user_message_queued", SessionID: s.id, RequestID: in.RequestID, Data: in})
		return nil
	})
}

// Attach sends the initial snapshot before registering the same sink for live
// events. prepare must enqueue its frames without blocking on a network write.
func (s *Session) Attach(ctx context.Context, key string, replay bool, prepare func(Snapshot) bool, send Send) error {
	return s.attach(ctx, context.Background(), key, replay, prepare, send)
}

func (s *Session) attach(ctx, lifetime context.Context, key string, replay bool, prepare func(Snapshot) bool, send Send) error {
	return change(ctx, s, func(st *state) error {
		if st.closing {
			return ErrClosed
		}
		if lifetime.Err() != nil {
			return invalidf("client not connected")
		}
		var snap Snapshot
		if replay {
			snap = st.snapshot(s.id)
		} else {
			snap.Stats = st.chain.ContextStats()
			if st.managed != nil {
				st.fillExecution(&snap)
			}
		}
		if !prepare(snap) || lifetime.Err() != nil {
			return invalidf("client not connected")
		}
		st.removeWatcher(key)
		entry := &watcher{send: send, done: lifetime.Done()}
		if entry.done != nil {
			entry.stop = context.AfterFunc(lifetime, func() {
				_ = change(s.root, s, func(st *state) error {
					if st.watchers[key] == entry {
						st.removeWatcher(key)
					}
					return nil
				})
			})
		}
		st.watchers[key] = entry
		st.lastActive = time.Now()
		return nil
	})
}

// Detach removes one subscriber while leaving the turn lifetime intact.
func (s *Session) Detach(ctx context.Context, key string) error {
	return change(ctx, s, func(st *state) error {
		st.removeWatcher(key)
		return nil
	})
}

func (st *state) removeWatcher(key string) {
	if entry := st.watchers[key]; entry != nil {
		if entry.stop != nil {
			entry.stop()
		}
		delete(st.watchers, key)
		st.lastActive = time.Now()
	}
}

func (st *state) publish(events ...Event) {
	st.publishPrepared(st.preparePublication(events)...)
}

// preparePublication is the best-effort path for notifications whose callers
// have already settled. Terminal results use confirmPublication to decide
// what completion they can report.
func (st *state) preparePublication(events []Event) []Event {
	prepared, err := st.confirmPublication(events)
	if err != nil {
		st.logPublicationError(err)
	}
	return prepared
}

func (st *state) confirmPublication(events []Event) ([]Event, error) {
	prepared := st.stagePublication(events)
	if st.managed == nil {
		return prepared, nil
	}
	return prepared, st.persistEvents(prepared)
}

func (st *state) stagePublication(events []Event) []Event {
	if st.managed == nil || len(events) == 0 {
		return events
	}
	st.lastActive = time.Now()
	prepared := make([]Event, 0, len(events))
	for _, event := range events {
		if st.writeDone != nil && (len(st.deferred) != 0 || conversation.EventPersists(event.Type)) {
			st.deferred = append(st.deferred, event)
			continue
		}
		prepared = append(prepared, stampEvent(event))
	}
	return prepared
}

func (st *state) logPublicationError(err error) {
	st.managed.service.options.Logger.Warn("Could not persist session events", "session_id", st.managed.id, "error", err)
}

func (st *state) publishPrepared(events ...Event) {
	if st.managed != nil {
		visible := events[:0]
		for _, event := range events {
			event.WillRunAgain = st.willRunAgain()
			// Only reuse the stamped live result after persistence has checked event.wire.
			if event.Type == "tool_call_result" && !conversation.EventPersists(event.Type) {
				event.wire = event.Wire()
			}
			// An unknown receipt releases the client without recording a turn
			// outcome in metadata, turn metrics or wake dispatch.
			if !reportsUnknownPublication(event) {
				st.recordUsage(event)
				if observer := st.managed.service.options.OnEvent; observer != nil {
					observer(event)
				}
			}
			if event.Type == "ask" || event.Type == "ask_settled" || event.Type == "turn_started" {
				st.changed()
			}
			if event.Type != "llm_call_finished" {
				visible = append(visible, event)
			}
		}
		events = visible
	}
	if len(events) == 0 {
		return
	}
	start := time.Now()
	for key, entry := range st.watchers {
		if !entry.send(events...) {
			st.removeWatcher(key)
		}
	}
	if st.managed != nil && st.managed.service.options.OnEventFanout != nil {
		elapsed := time.Since(start)
		for _, event := range events {
			st.managed.service.options.OnEventFanout(event.Type, elapsed)
		}
	}
}

// Snapshot returns the last confirmed history and any in-flight state.
func (s *Session) Snapshot(ctx context.Context) (Snapshot, error) {
	return invoke(ctx, s, func(st *state) (Snapshot, error) {
		if st.closing {
			return Snapshot{}, ErrClosed
		}
		return st.snapshot(s.id), nil
	})
}

func (st *state) fillExecution(snap *Snapshot) {
	m := st.managed
	snap.Execution = m.binding.execution(m)
	w := m.binding.window
	snap.SelectedTools = append([]string{}, w.Selected...)
	snap.ToolNames = m.service.options.Tools.AvailableNames(w.Selected, w.Catalog)
	snap.toolConflict = m.binding.restoreConflict
}

func (st *state) snapshot(id string) Snapshot {
	questions := make([]Question, 0, len(st.questions))
	for _, waiting := range st.questions {
		questions = append(questions, waiting.question)
	}
	slices.SortFunc(questions, func(a, b Question) int { return a.CreatedAt.Compare(b.CreatedAt) })
	snapshot := Snapshot{
		ID: id, Messages: st.chain.Window(), Pending: st.inbox.pending(),
		Uncommitted:      slices.Clone(st.uncommitted),
		UncommittedTools: slices.Concat([]PendingTool{}, st.uncommittedTools), ToolTimings: emptyTimings(st.toolTimings), Questions: questions, Status: st.status(),
		TurnStartedAt: st.startedAt,
	}
	if st.managed != nil {
		pending := make(map[string]bool, len(st.questions))
		for id := range st.questions {
			pending[id] = true
		}
		snapshot.Replay, snapshot.Events = st.chain.Replay(pending)
		snapshot.Metadata = cloneMetadata(st.managed.metadata)
		snapshot.Metadata.Tags = cleanTags(snapshot.Metadata.Tags)
		snapshot.Metadata.TagMeta = cleanTagMeta(snapshot.Metadata.TagMeta, snapshot.Metadata.Tags)
		if snapshot.Metadata.Usage == nil {
			snapshot.Metadata.Usage = &storage.SessionUsage{}
		}
		st.fillExecution(&snapshot)
		snapshot.Stats = st.chain.ContextStats()
		snapshot.Backend = st.managed.store.Name()
		snapshot.SkillsInfo = st.managed.binding.skillsInfo()
		snapshot.Skills = make([]string, 0)
		snapshot.Rules = make([]string, 0)
		for _, sk := range st.managed.binding.resources.Skills {
			snapshot.Skills = append(snapshot.Skills, sk.Name)
		}
		for _, rl := range st.managed.binding.resources.Rules {
			snapshot.Rules = append(snapshot.Rules, rl.Source.Path)
		}
	}
	return snapshot

}

func (st *state) status() string {
	status := "idle"
	if len(st.questions) != 0 {
		status = "waiting"
	} else if st.active != nil {
		status = "working"
	}
	return status
}

// Interrupt cancels the turn and drops the input present at admission. Inputs
// posted while the turn settles can still start a successor turn.
func (s *Session) Interrupt(ctx context.Context) error {
	settled, err := s.beginInterrupt(ctx)
	if err != nil {
		return err
	}
	return s.waitInterrupt(ctx, settled)
}

type interruptReceipt struct {
	turn   <-chan struct{}
	asides []<-chan struct{}
	at     time.Time
}

func (s *Session) beginInterrupt(ctx context.Context) (interruptReceipt, error) {
	return invoke(ctx, s, func(st *state) (interruptReceipt, error) {
		if st.closing || s.root.Err() != nil {
			return interruptReceipt{}, ErrClosed
		}
		receipt := interruptReceipt{asides: st.cancelAsides(), at: time.Now()}
		if dream := st.invalidateDream(); dream != nil {
			receipt.asides = append(receipt.asides, dream)
		}
		ids := st.inbox.discardQueue()
		if st.compact != nil {
			st.compact.cancel()
			st.publish(Event{Type: "interrupted", SessionID: s.id, Data: ids})
			receipt.turn = st.compact.done
			return receipt, nil
		}
		if st.active == nil {
			st.publish(Event{Type: "interrupted", SessionID: s.id, Data: ids})
			return receipt, nil
		}
		st.interrupted = append(st.interrupted, ids)
		st.interruptQuestions()
		st.clearUncommitted()
		st.active.cancel()
		receipt.turn = st.active.settled
		return receipt, nil
	})
}

func (s *Session) waitInterrupt(ctx context.Context, receipt interruptReceipt) error {
	if err := s.waitTurnInterrupt(ctx, receipt.turn); err != nil {
		return err
	}
	return s.waitAsides(ctx, receipt.at.Add(asideInterruptWait), receipt.asides)
}

func (s *Session) waitTurnInterrupt(ctx context.Context, settled <-chan struct{}) error {
	if settled == nil {
		return nil
	}
	wait := time.NewTimer(s.interruptWait())
	defer wait.Stop()
	select {
	case <-settled:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	case <-wait.C:
		return change(context.WithoutCancel(ctx), s, func(st *state) error {
			if st.active == nil || st.active.settled != settled {
				return nil
			}
			logger := slog.Default()
			if st.managed != nil {
				logger = st.managed.service.options.Logger
			}
			logger.ErrorContext(ctx, "Session worker stalled during interrupt", "session_id", s.id)
			if st.managed != nil && st.managed.service.options.OnWorkerStall != nil {
				st.managed.service.options.OnWorkerStall(s.id)
			}
			events := []Event{st.active.event("notice", map[string]any{"level": "error", "message": "worker did not stop after cancellation"})}
			for _, ids := range st.interrupted {
				events = append(events, st.active.event("interrupted", ids))
			}
			for _, event := range st.preparePublication(events) {
				st.publishPrepared(event)
			}
			st.interrupted = nil
			return nil
		})
	}
}

// Close stops the owner and waits for outstanding work to settle.
func (s *Session) Close(ctx context.Context) error {
	s.stop()
	return waitClosed(ctx, s.done)
}

func waitClosed(ctx context.Context, done <-chan struct{}) error {
	select {
	case <-done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (s *Session) startTurn(st *state) {
	st.leaveDreamIdle()
	batch := st.inbox.beginBatch()
	ctx, cancel := context.WithCancel(s.root)
	t := &Turn{session: s, context: ctx, inputs: batch, RequestID: batch[0].RequestID, cancel: cancel, settled: make(chan struct{})}
	st.active = t
	st.startedAt = ptr(time.Now().UTC())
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
	t.preparedCompact = nil
	if result.DurationMS == 0 && st.startedAt != nil {
		result.DurationMS = time.Since(*st.startedAt).Milliseconds()
	}
	preparing := st.inbox.discardBatch()
	st.active = nil
	st.startedAt = nil
	st.clearUncommitted()
	var events []Event
	if len(preparing) != 0 && !errors.Is(result.Err, ErrUncertainHistory) {
		events = append(events, t.event("user_messages_dropped", preparing))
	}
	uncertain := errors.Is(result.Err, ErrUncertainHistory)
	completed := false
	if canceled || len(st.interrupted) != 0 {
		for index, ids := range st.interrupted {
			if index == 0 && !uncertain {
				ids = append(preparing, ids...)
			}
			events = append(events, t.event("interrupted", ids))
		}
		events = st.preparePublication(events)
	} else {
		events, uncertain = st.settleTurnResult(t, result, events)
		if !uncertain && result.Err == nil && st.dreamDelay() > 0 {
			completed = slices.ContainsFunc(events, func(event Event) bool {
				settled, ok := event.Data.(Result)
				return event.Type == "turn_result" && ok && settled.Err == nil
			})
		}
	}
	for _, event := range events {
		st.publishPrepared(event)
	}
	if uncertain {
		st.publish(t.event("session_history_refreshed", st.snapshot(t.session.id)))
	}
	if completed {
		st.dream.idleSince = time.Now()
	}
	st.interrupted = nil
	st.changed()
	close(t.settled)
}

func messageID() string {
	var bytes [16]byte
	rand.Read(bytes[:])
	bytes[6] = bytes[6]&0x0f | 0x40
	bytes[8] = bytes[8]&0x3f | 0x80
	return fmt.Sprintf("%x-%x-%x-%x-%x", bytes[:4], bytes[4:6], bytes[6:8], bytes[8:10], bytes[10:])
}

func (s *Session) interruptWait() time.Duration {
	if s.managed != nil && s.managed.service.options.InterruptWait > 0 {
		return s.managed.service.options.InterruptWait
	}
	return 18 * time.Second
}

func stampEvent(e Event) Event {
	if e.RequestID == "" {
		e.RequestID = strings.ReplaceAll(messageID(), "-", "")
	}
	if e.CreatedAt == "" {
		e.CreatedAt = stamp(time.Now())
	}
	if e.Type == "session_init" && e.UUID == "" {
		e.UUID = strings.ReplaceAll(messageID(), "-", "")
	}
	return e
}

func (st *state) clearUncommitted() {
	st.uncommitted, st.uncommittedTools, st.toolTimings = nil, nil, nil
}

func emptyTimings(timings map[string]ToolTiming) map[string]ToolTiming {
	if timings == nil {
		return map[string]ToolTiming{}
	}
	return maps.Clone(timings)
}
