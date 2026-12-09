package session

import (
	"errors"
	"slices"
)

// settleTurnResult puts a confirmed terminal batch on the wire, or reports
// failure in the same turn slot. An indeterminate append leaves the confirmed
// prefix alone until a later write can recover the tail.
func (st *state) settleTurnResult(t *Turn, result Result, preceding []Event) ([]Event, bool) {
	events := append(preceding, t.resultEvents(result)...)
	if errors.Is(result.Err, ErrUncertainHistory) {
		return st.stagePublication(events), true
	}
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

func (result Result) withTerminalWriteError(err error) Result {
	messages := slices.Clone(result.Errors)
	if len(messages) == 0 && result.Err != nil {
		messages = append(messages, result.Err.Error())
	}
	result.Errors = append(messages, err.Error())
	result.Err = errors.Join(result.Err, err)
	result.Subtype, result.Text = "error_during_execution", ""
	return result
}
