package session

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"time"
)

// AskCancelToken is the directed answer used by clients to cancel a question.
const AskCancelToken = "__wing_ask_cancelled__"

// Question contains the original tool question data for live and replay views.
type Question struct {
	ToolCallID string
	Questions  json.RawMessage
	CreatedAt  time.Time
}

// Answer records the single terminal state of a question.
type Answer struct {
	Question Question
	State    string
	Text     *string
	// Input is present only for an accepted directed reply, including a caller's cancel token.
	// Wire projects the settlement without the ingress audit metadata.
	Input *Input
}

type pendingQuestion struct {
	turn     *Turn
	question Question
	result   chan askResult
}

type askResult struct {
	text  string
	err   error
	input *Input
}

// Ask registers a tool question and returns the exact directed user answer.
func (t *Turn) Ask(ctx context.Context, callID string, questions json.RawMessage, timeout time.Duration) (string, error) {
	waiting := &pendingQuestion{
		turn: t, result: make(chan askResult, 1),
		question: Question{ToolCallID: callID, Questions: slices.Clone(questions), CreatedAt: time.Now()},
	}
	if err := t.update(ctx, func(st *state) error {
		if err := ctx.Err(); err != nil {
			return err
		}
		if _, exists := st.questions[callID]; exists {
			return errors.New("tool call already has a pending question")
		}
		st.questions[callID] = waiting
		if err := st.publishRequired(t.event("ask", waiting.question)); err != nil {
			delete(st.questions, callID)
			return err
		}
		return nil
	}); err != nil {
		return "", err
	}

	timer := time.NewTimer(timeout)
	defer timer.Stop()
	var result askResult
	select {
	case result = <-waiting.result:
		// Snapshot.Execute checks the tool context, which shares the turn's cancellation.
		if errors.Is(result.err, context.Canceled) {
			<-t.context.Done()
		}
	case <-timer.C:
		result = t.endWaiting(waiting, "expired", context.DeadlineExceeded)
	case <-ctx.Done():
		result = t.endWaiting(waiting, "interrupted", ctx.Err())
	}
	return result.text, result.err
}

func (t *Turn) endWaiting(waiting *pendingQuestion, status string, cause error) askResult {
	_ = change(context.Background(), t.session, func(st *state) error {
		if st.questions[waiting.question.ToolCallID] == waiting {
			st.settleQuestion(waiting, status, nil, askResult{err: cause})
		}
		return nil
	})
	// If a reply or interrupt beat the timeout to the owner, honor its result.
	select {
	case outcome := <-waiting.result:
		return outcome
	default:
		return askResult{err: cause}
	}
}

func (st *state) answer(waiting *pendingQuestion, input Input) {
	result := askResult{text: input.Content, input: &input}
	if strings.TrimSpace(input.Content) == AskCancelToken {
		st.settleQuestion(waiting, "cancelled", nil, result)
	} else {
		st.settleQuestion(waiting, "answered", &input.Content, result)
	}
}

func (waiting *pendingQuestion) settledEvent(status string, answer *string, input *Input) Event {
	return waiting.turn.event("ask_settled", Answer{Question: waiting.question, State: status, Text: answer, Input: input})
}

func (st *state) settleQuestion(waiting *pendingQuestion, status string, answer *string, result askResult) {
	delete(st.questions, waiting.question.ToolCallID)
	st.publish(waiting.settledEvent(status, answer, result.input))
	waiting.result <- result
}

// interruptQuestions can wake Ask before cancellation is visible. The owner must
// cancel the active turn in the same operation, before waiting for any tool.
func (st *state) interruptQuestions() {
	waiters := make([]*pendingQuestion, 0, len(st.questions))
	events := make([]Event, 0, len(st.questions))
	for _, waiting := range st.questions {
		waiters = append(waiters, waiting)
		events = append(events, waiting.settledEvent("interrupted", nil, nil))
	}
	events = st.preparePublication(events)
	for index, waiting := range waiters {
		delete(st.questions, waiting.question.ToolCallID)
		// If a message append is in flight, all these events are deferred
		// together. Settle the waiters while their notifications wait on it.
		if len(events) != 0 {
			st.publishPrepared(events[index])
		}
		waiting.result <- askResult{err: context.Canceled}
	}
}
