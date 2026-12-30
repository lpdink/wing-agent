package session

import (
	"context"
	"errors"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

var ErrAsideInterrupted = errors.New("aside interrupted")

// AsideRequest is a frozen input to one read-only model call.
type AsideRequest struct {
	SessionID string
	RequestID string
	Purpose   string
	Tail      conversation.Message
	Execution Execution
	History   []conversation.Message
}

type AsideResult struct {
	Content       string
	Reasoning     string
	StopReason    *string
	ToolsIgnored  []string
	ToolAttempted bool
	Usage         conversation.Usage
	CacheExpected *int64
	CacheVerdict  string
	DurationMS    int64
	Model         string
}

type RunAside func(context.Context, AsideRequest, func(kind, text string)) (AsideResult, error)

type asideFlight struct {
	cancel context.CancelFunc
	done   chan struct{}
}

// Aside runs on the caller's stack. The owner freezes the request and settles
// its events, while the model call and diagnostic accounting run outside it.
func (s *Service) Aside(ctx context.Context, id, requestID, purpose string, tail conversation.Message) (AsideResult, error) {
	if !requestIDPattern.MatchString(requestID) {
		return AsideResult{}, invalidf("request_id must be 1–64 ASCII letters, digits, underscores or hyphens")
	}
	if tail.Role != conversation.RoleUser {
		return AsideResult{}, invalidf("aside tail must be a user message")
	}
	if s.options.RunAside == nil {
		return AsideResult{}, ErrUnsupported
	}
	owner, err := s.ensure(ctx, id)
	if err != nil {
		return AsideResult{}, err
	}
	work, stop := context.WithCancel(ctx)
	defer stop()
	flight := asideFlight{cancel: stop, done: make(chan struct{})}
	events := asideEvents{owner: owner, requestID: requestID, purpose: purpose}
	request, err := invoke(ctx, owner, func(st *state) (AsideRequest, error) {
		if st.closing || st.replacing != nil || owner.root.Err() != nil {
			return AsideRequest{}, ErrBusy
		}
		if _, exists := st.asides[requestID]; exists || st.dream.flight != nil && st.dream.flight.requestID == requestID {
			return AsideRequest{}, invalidf("request_id already in flight for an aside")
		}
		if st.managed.binding.pendingPublication != nil {
			return AsideRequest{}, ErrUncertainHistory
		}
		if st.asides == nil {
			st.asides = make(map[string]asideFlight)
		}
		st.asides[requestID] = flight
		st.publish(events.wire().Started())
		return st.asideRequest(requestID, purpose, tail)
	})
	if err != nil {
		return AsideResult{}, err
	}
	result, runErr := s.options.RunAside(work, request, events.delta(work))
	settleErr := change(context.WithoutCancel(ctx), owner, func(st *state) error {
		defer close(flight.done)
		delete(st.asides, requestID)
		st.publish(events.wire().Terminal(result, runErr))
		return nil
	})
	return result, errors.Join(runErr, settleErr)
}

func (st *state) asideRequest(requestID, purpose string, tail conversation.Message) (AsideRequest, error) {
	if err := st.refreshTools(); err != nil {
		return AsideRequest{}, err
	}
	return AsideRequest{SessionID: st.managed.id, RequestID: requestID, Purpose: purpose, Tail: tail,
		Execution: st.managed.binding.execution(st.managed), History: st.chain.Window()}, nil
}

type asideEvents struct {
	owner              *Session
	requestID, purpose string
}

// AsideWire carries the routing identity shared by one aside's frames.
type AsideWire struct {
	SessionID, RequestID, Purpose string
}

func (a asideEvents) wire() AsideWire {
	return AsideWire{a.owner.id, a.requestID, a.purpose}
}

func (a AsideWire) Started() Event { return a.event("aside_started", nil) }

func (a AsideWire) Delta(kind, text string) Event {
	return a.event("aside_delta", map[string]any{"kind": kind, "content": text})
}

func (a AsideWire) event(kind string, fields map[string]any) Event {
	if fields == nil {
		fields = make(map[string]any)
	}
	fields["purpose"] = a.Purpose
	return Event{Type: kind, SessionID: a.SessionID, RequestID: a.RequestID, Data: fields}
}

func (a asideEvents) delta(ctx context.Context) func(kind, text string) {
	return func(kind, text string) {
		_ = change(ctx, a.owner, func(st *state) error {
			if ctx.Err() == nil {
				st.publish(a.wire().Delta(kind, text))
			}
			return nil
		})
	}
}

func (a AsideWire) Terminal(result AsideResult, err error) Event {
	if err == nil {
		return a.event("aside_done", result.eventFields())
	}
	message := err.Error()
	if errors.Is(err, ErrAsideInterrupted) {
		message = "interrupted"
	}
	return a.event("aside_failed", map[string]any{"message": message})
}

func (r AsideResult) eventFields() map[string]any {
	fields := map[string]any{
		"content": r.Content, "prompt_tokens": r.Usage.PromptTokenCount(),
		"completion_tokens": r.Usage.CompletionTokenCount(), "cached_tokens": r.Usage.CachedTokenCount(),
		"tools_ignored": r.ToolsIgnored, "cache_verdict": r.CacheVerdict,
		"duration_ms": r.DurationMS, "model": r.Model,
	}
	if r.Reasoning != "" {
		fields["reasoning_content"] = r.Reasoning
	}
	if r.StopReason != nil {
		fields["stop_reason"] = *r.StopReason
	}
	if r.CacheExpected != nil {
		fields["cache_expected_tokens"] = *r.CacheExpected
	}
	return fields
}

func (st *state) cancelAsides() []<-chan struct{} {
	settled := make([]<-chan struct{}, 0, len(st.asides))
	for _, flight := range st.asides {
		flight.cancel()
		settled = append(settled, flight.done)
	}
	return settled
}

// Match the public interruption budget for aside cleanup. Context cancels once.
const asideInterruptWait = 15 * time.Second

func (s *Session) waitAsides(ctx context.Context, deadline time.Time, asides []<-chan struct{}) error {
	if len(asides) == 0 {
		return nil
	}
	wait := time.NewTimer(time.Until(deadline))
	defer wait.Stop()
	for index, settled := range asides {
		select {
		case <-settled:
			continue
		default:
		}
		select {
		case <-settled:
		case <-ctx.Done():
			return ctx.Err()
		case <-wait.C:
			return change(context.WithoutCancel(ctx), s, func(st *state) error {
				for _, pending := range asides[index:] {
					select {
					case <-pending:
						continue
					default:
					}
					st.managed.service.options.Logger.WarnContext(ctx, "Aside did not stop after cancellation", "session_id", s.id)
					st.publish(Event{Type: "notice", SessionID: s.id, Data: map[string]any{
						"level": "warning", "message": "Aside did not stop after cancellation; session remains loaded",
					}})
					break
				}
				return nil
			})
		}
	}
	return nil
}
