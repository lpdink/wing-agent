package session

import (
	"encoding/json"
	"errors"
	"slices"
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
func reconcileTurnMetadata(meta *storage.Metadata, chain *conversation.Chain) bool {
	recorded, _ := sessionEpoch("", meta.LastTurnEnd, time.Local)
	for _, node := range slices.Backward(chain.Full()) {
		event := node.Event
		if event == nil || event.Type != "turn_result" {
			continue
		}
		finished, ok := sessionEpoch("", &event.Timestamp, time.Local)
		if !ok || !finished.After(recorded) {
			return false
		}
		var subtype string
		if json.Unmarshal(event.Payload["subtype"], &subtype) != nil || subtype == "" {
			return false
		}
		meta.LastTurnEnd, meta.LastTurnSubtype = ptr(event.Timestamp), ptr(subtype)
		return true
	}
	return false
}
