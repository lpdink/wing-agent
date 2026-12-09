package conversation

import (
	"encoding/json"
	"fmt"
	"strings"
)

// Event is a history event with protocol fields in Payload. Topology is kept
// alongside the payload so that replay never exposes storage links.
type Event struct {
	UUID          string
	ParentUUID    string
	UnzipLastUUID string
	Type          string
	Payload       RawRecord
}

var knownEvents = strings.Fields(`error delivered notice text reasoning tool_call
 tool_execution_timing tool_call_stream tool_call_result llm_call_metrics llm_call_finished
 ask ask_settled done turn_started user_message_queued user_message_committed user_messages_dropped
 user_message_accepted diff_content assistant_turn tool_result_turn turn_result sync_session
 session_history_refreshed session_state_changed interrupted compact_done settings_changed
 session_init context_stats branch_targets`)

func decodeEvent(raw RawRecord) (Event, error) {
	kind := textField(raw, "type")
	if !registeredEvent(kind) {
		return Event{}, fmt.Errorf("%w: %q", ErrUnknownEvent, kind)
	}
	var coordinates struct {
		UUID          string `json:"uuid"`
		ParentUUID    string `json:"parent_uuid"`
		UnzipLastUUID string `json:"unzip_last_uuid"`
	}
	fields := RawRecord{"uuid": raw["uuid"], "parent_uuid": raw["parent_uuid"], "unzip_last_uuid": raw["unzip_last_uuid"]}
	data, err := json.Marshal(withoutFields(fields))
	if err != nil {
		return Event{}, err
	}
	if err := json.Unmarshal(data, &coordinates); err != nil {
		return Event{}, err
	}
	return Event{
		UUID: coordinates.UUID, ParentUUID: coordinates.ParentUUID, UnzipLastUUID: coordinates.UnzipLastUUID,
		Type: kind, Payload: withoutFields(raw, "role", "type", "uuid", "parent_uuid", "unzip_last_uuid", "target", "ts"),
	}, nil
}

func registeredEvent(kind string) bool {
	for _, known := range knownEvents {
		if known == kind {
			return true
		}
	}
	return false
}

func encodeEvent(event Event, timestamp string) (RawRecord, error) {
	if !registeredEvent(event.Type) {
		return nil, fmt.Errorf("%w: %q", ErrUnknownEvent, event.Type)
	}
	row := withoutFields(event.Payload, "role", "type", "uuid", "parent_uuid", "unzip_last_uuid", "target", "ts")
	if event.Type == "turn_result" {
		delete(row, "result")
	}
	if event.Type == "done" {
		delete(row, "turn")
	}
	row["role"], row["type"] = jsonString("event"), jsonString(event.Type)
	setText(row, "uuid", event.UUID)
	setText(row, "parent_uuid", event.ParentUUID)
	setText(row, "unzip_last_uuid", event.UnzipLastUUID)
	setText(row, "ts", timestamp)
	return row, nil
}

func setText(row RawRecord, key, value string) {
	if value == "" {
		delete(row, key)
	} else {
		row[key] = jsonString(value)
	}
}
