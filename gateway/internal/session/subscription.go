package session

import (
	"slices"
	"strings"
)

// The public event vocabulary is shared with Python wing.event.EVENT_TYPES.
const eventKinds = "aside_delta aside_done aside_failed aside_started ask ask_settled assistant_turn branch_targets " +
	"compact_done context_stats delivered diff_content done error interrupted llm_call_finished llm_call_metrics notice " +
	"reasoning session_history_refreshed session_init session_state_changed settings_changed sync_session text tool_call " +
	"tool_call_result tool_call_stream tool_execution_timing tool_result_turn turn_result turn_started user_message_accepted " +
	"user_message_committed user_message_queued user_messages_dropped"

var knownEventKinds = strings.Fields(eventKinds)

type kindFilter map[string]struct{}

func normalizeKinds(kinds []string) (kindFilter, error) {
	if kinds == nil {
		return nil, nil
	}
	filter := make(kindFilter, len(kinds))
	var unknown []string
	for _, kind := range kinds {
		if _, found := slices.BinarySearch(knownEventKinds, kind); !found {
			unknown = append(unknown, kind)
		}
		filter[kind] = struct{}{}
	}
	if len(unknown) > 0 {
		slices.Sort(unknown)
		return nil, invalidf("unknown event kind(s): %s (known: %s)",
			strings.Join(slices.Compact(unknown), ", "), strings.Join(knownEventKinds, ", "))
	}
	return filter, nil
}

func (f kindFilter) wrap(send Send) Send {
	if f == nil {
		return send
	}
	return func(events ...Event) bool {
		var matching []Event
		for _, event := range events {
			if _, ok := f[event.Type]; ok {
				matching = append(matching, event)
			}
		}
		return len(matching) == 0 || send(matching...)
	}
}
