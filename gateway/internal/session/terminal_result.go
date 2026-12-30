package session

import (
	"errors"
	"slices"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

// settleTurnResult puts a confirmed terminal batch on the wire, or reports
// failure in the same turn slot. An indeterminate append leaves the confirmed
// prefix alone until a later write can recover the tail.
func (st *state) settleTurnResult(t *Turn, result Result, preceding []Event) ([]Event, bool) {
	if errors.Is(result.Err, ErrUncertainHistory) {
		if errors.Is(result.Err, storage.ErrAppendPublicationUnknown) {
			result.Subtype, result.Text = "outcome_unknown", ""
		}
		return st.stagePublication(append(preceding, t.resultEvents(result)...)), true
	}
	events := append(preceding, t.resultEvents(result)...)
	prepared, err := st.confirmPublication(events)
	if err == nil {
		return prepared, false
	}
	st.logPublicationError(err)
	if errors.Is(err, ErrUncertainHistory) {
		return st.stagePublication(append(preceding, t.resultEvents(result.withTerminalWriteError(err))...)), true
	}
	if result.Err != nil && result.Subtype != "error_max_turns" {
		// The failure report itself was rejected. The original execution error
		// is still the authoritative live result.
		return prepared, false
	}

	// A rejected completion left no terminal rows. Give the error report one
	// chance to persist, then deliver it even if storage is still unavailable.
	failure := result.withTerminalWriteError(err)
	report := append(preceding, t.resultEvents(failure)...)
	prepared, err = st.confirmPublication(report)
	if err == nil {
		return prepared, false
	}
	st.logPublicationError(err)
	if errors.Is(err, ErrUncertainHistory) {
		return st.stagePublication(append(preceding, t.resultEvents(failure.withTerminalWriteError(err))...)), true
	}
	return prepared, false
}

func (t *Turn) resultEvents(result Result) []Event {
	events := []Event{t.event("turn_result", result)}
	if result.Err != nil && result.Subtype != "error_max_turns" {
		events = append(events, t.event("error", result.Err.Error()))
	}
	return append(events, t.event("done", result))
}

func reportsUnknownPublication(event Event) bool {
	result, ok := event.Data.(Result)
	return event.Type == "turn_result" && ok && errors.Is(result.Err, storage.ErrAppendPublicationUnknown)
}

func (result Result) withTerminalWriteError(err error) Result {
	messages := slices.Clone(result.Errors)
	if len(messages) == 0 && result.Err != nil {
		messages = append(messages, result.Err.Error())
	}
	result.Errors = append(messages, err.Error())
	result.Err = errors.Join(result.Err, err)
	result.Subtype, result.Text = "error_during_execution", ""
	if errors.Is(result.Err, storage.ErrAppendPublicationUnknown) {
		result.Subtype = "outcome_unknown"
	}
	return result
}

// A fresh store can confirm an abandoned completion after the previous owner
// reported it as unknown. The newest confirmed result can advance metadata,
// but a newer live failure report still owns its metadata timestamp.
func reconcileTurnMetadata(meta *storage.Metadata, result *conversation.TurnEnd) bool {
	if result == nil || result.Subtype == "" {
		return false
	}
	recorded, _ := sessionEpoch("", meta.LastTurnEnd, time.Local)
	finished, ok := sessionEpoch("", &result.Timestamp, time.Local)
	if !ok || !finished.After(recorded) {
		return false
	}
	meta.LastTurnEnd, meta.LastTurnSubtype = ptr(result.Timestamp), ptr(result.Subtype)
	return true
}

// needsTurnResult reports whether older summary links may hold a completion
// metadata has not recorded. A valid completion at or after LastInteraction
// is trusted; missing fields, a newer accepted input, or a legacy metadata
// row without LastInteraction stays eligible for one targeted lookup.
func needsTurnResult(meta *storage.Metadata) bool {
	if meta == nil {
		return false
	}
	if meta.LastTurnSubtype == nil || strings.TrimSpace(*meta.LastTurnSubtype) == "" {
		return true
	}
	lastTurn, ok := sessionEpoch("", meta.LastTurnEnd, time.Local)
	if !ok {
		return true
	}
	if meta.LastInteraction == nil {
		return true
	}
	interaction, ok := sessionEpoch("", meta.LastInteraction, time.Local)
	return !ok || interaction.After(lastTurn)
}
