package conversation

import (
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strings"
)

// Event is a history event with protocol fields in Payload. Topology and the
// disk row's timestamp are retained independently of protocol fields.
type Event struct {
	UUID          string
	ParentUUID    string
	UnzipLastUUID string
	Type          string
	Payload       RawRecord
	Timestamp     string

	emptyUUID, emptyParent, emptyUnzip bool
}

type eventSchema struct {
	persist bool
	fields  map[string]eventField
}

type eventField struct {
	kind     string
	required bool
	fallback json.RawMessage
}

// Field specifications are name:type for required, name:type? for nullable,
// and name:type=JSON for defaulted fields. Arrays specify their element type.
func eventFields(persist bool, specs string) eventSchema {
	fields := make(map[string]eventField)
	for _, spec := range strings.Fields(specs) {
		name, spec, _ := strings.Cut(spec, ":")
		kind, fallback, hasDefault := strings.Cut(spec, "=")
		fields[name] = eventField{
			kind: strings.TrimSuffix(kind, "?"), required: !hasDefault && !strings.HasSuffix(kind, "?"),
			fallback: json.RawMessage(fallback),
		}
	}
	return eventSchema{persist, fields}
}

// EventPersists reports the default history policy of a known protocol event.
func EventPersists(kind string) bool {
	return eventSchemas[kind].persist
}

func replaysEvent(kind string) bool {
	switch kind {
	case "ask", "ask_settled", "diff_content", "interrupted", "error", "compact_done":
		return true
	}
	return false
}

var commonEventFields = eventFields(false, `created_at:d request_id:s session_id:s?`).fields

var snapshotEvent = eventFields(false, `messages:[]o=[] uncommitted:o? uncommitted_tools:[]o=[] events:[]o=[] pending_user_messages:[]o status:idle|inactive|working|waiting turn_started_at:s? tool_execution_timings:o={} agent:o? name:s? draft:s? usage:o?`)

func EventKinds() []string {
	return slices.Sorted(maps.Keys(eventSchemas))
}

var eventSchemas = map[string]eventSchema{
	"aside_delta":               eventFields(false, `purpose:s="" kind:text|reasoning content:s=""`),
	"aside_done":                eventFields(false, `purpose:s="" content:s="" reasoning_content:s? stop_reason:s? prompt_tokens:i=0 completion_tokens:i=0 cached_tokens:i=0 tools_ignored:[]s=[] cache_expected_tokens:i? cache_verdict:s="" duration_ms:i=0 model:s=""`),
	"aside_failed":              eventFields(false, `purpose:s="" message:s=""`),
	"aside_started":             eventFields(false, `purpose:s=""`),
	"ask":                       eventFields(true, `tool_call_id:s="" questions:[]o`),
	"ask_settled":               eventFields(true, `tool_call_id:s="" questions:[]o state:answered|cancelled|expired|interrupted answer:s?`),
	"assistant_turn":            eventFields(false, `content_blocks:[]o ts:s? model:s="" stop_reason:s? usage:o?`),
	"branch_targets":            eventFields(false, `targets:[]o=[]`),
	"compact_done":              eventFields(true, `original_tokens:integer compressed_tokens:integer model:s=""`),
	"context_stats":             eventFields(false, `message_count:i total_tokens:i context_window_tokens:i=0 system_prompt_parts:[]s=[]`),
	"delivered":                 eventFields(false, ``),
	"diff_content":              eventFields(true, `path:s old_text:s? new_text:s old_start_line:i new_start_line:i tool_call_id:s`),
	"done":                      eventFields(true, ``),
	"error":                     eventFields(true, `status_code:i=500 message:s="" error_code:s? detail:s?`),
	"interrupted":               eventFields(true, `dropped_request_ids:[]s`),
	"llm_call_finished":         eventFields(false, `stop_reason:s?`),
	"llm_call_metrics":          eventFields(false, `model:s="" provider:s="" prompt_tokens:i completion_tokens:i cached_tokens:i first_chunk_rt_ms:f tokens_per_sec:f stop_reason:s? duration_ms:i=0 cache_expected_tokens:i? cache_verdict:s="" cache_diverged:s=""`),
	"notice":                    eventFields(false, `level:info|warning|error="info" message:s="" attempt:i? max_attempts:i? retry_in_s:f?`),
	"reasoning":                 eventFields(false, `content:s`),
	"session_history_refreshed": snapshotEvent,
	"session_init":              eventFields(false, `tools:[]s=[] model:s="" permission_mode:s="default" cwd:s=""`),
	"session_state_changed":     eventFields(false, `model:s? model_id:s? provider_name:s? model_display_name:s? thinking:b? reasoning_effort:s? yolo:b? title:s? agent:s?`),
	"settings_changed":          eventFields(false, `changed:[]s restart_required:[]s setup_mode_exited:b=false fingerprint:s`),
	"sync_session":              snapshotEvent,
	"text":                      eventFields(false, `content:s`),
	"tool_call":                 eventFields(false, `tool_name:s tool_args:o tool_call_id:s`),
	"tool_call_result":          eventFields(false, `tool_name:s tool_args:o tool_call_id:s tool_result:s tool_success:b model:s="" tool_media:[]o duration_ms:i?`),
	"tool_call_stream":          eventFields(false, `tool_call_id:s tool_name:s args_fragment:s="" is_final:b=false`),
	"tool_execution_timing":     eventFields(false, `tool_call_id:s timing:o`),
	"tool_result_turn":          eventFields(false, `tool_use_id:s tool_name:s content:s is_error:b=false interrupted:b?`),
	"turn_result":               eventFields(true, `subtype:s="success" is_error:b=false result:s? num_turns:i=0 duration_ms:i=0 usage:o? errors:[]s=[]`),
	"turn_started":              eventFields(true, ``),
	"user_message_accepted":     eventFields(true, `content:s origin_request_id:s="" origin_session_id:s? sender:user|agent|wake|system|compaction|mixed?`),
	"user_message_committed":    eventFields(false, `message_uuid:s ts:s? origin_request_ids:[]s content:s media:[]o origin_session_id:s? sender:user|agent|wake|system|compaction|mixed?`),
	"user_message_queued":       eventFields(false, `origin_request_id:s content:s media:[]o origin_session_id:s? sender:user|agent|wake|system|compaction|mixed?`),
	"user_messages_dropped":     eventFields(false, `origin_request_ids:[]s`),
}

func decodeEvent(raw RawRecord) (Event, error) {
	event := Event{Type: textField(raw, "type"), Timestamp: textField(raw, "ts")}
	fields := raw
	_, hasTime := raw["created_at"]
	_, hasRequest := raw["request_id"]
	if !hasTime || !hasRequest {
		diskTime := event.Timestamp
		if !hasTime {
			if _, ok := normalizeEventTime(jsonString(diskTime)); !ok {
				diskTime = "1970-01-01T00:00:00Z"
			}
		}
		fields = eventDefaults(raw, diskTime, func() string { return requestID(textField(raw, "uuid")) })
	}
	payload, err := normalizeEvent(event.Type, fields)
	if err != nil {
		return Event{}, err
	}
	event.Payload = payload
	for _, field := range []struct {
		key      string
		value    *string
		wasEmpty *bool
	}{
		{"uuid", &event.UUID, &event.emptyUUID},
		{"parent_uuid", &event.ParentUUID, &event.emptyParent},
		{"unzip_last_uuid", &event.UnzipLastUUID, &event.emptyUnzip},
	} {
		if !absent(raw[field.key]) {
			if err := json.Unmarshal(raw[field.key], field.value); err != nil {
				return Event{}, fmt.Errorf("event %s: %w", field.key, err)
			}
			*field.wasEmpty = *field.value == ""
		}
	}
	return event, nil
}

func normalizeEvent(kind string, raw RawRecord) (RawRecord, error) {
	schema, ok := eventSchemas[kind]
	if !ok {
		return nil, fmt.Errorf("%w: %q", ErrUnknownEvent, kind)
	}
	payload := make(RawRecord, len(schema.fields)+len(commonEventFields))
	for _, fields := range []map[string]eventField{commonEventFields, schema.fields} {
		for key, field := range fields {
			value := raw[key]
			if len(value) == 0 {
				value = field.fallback
			}
			if absent(value) {
				if field.required || (len(raw[key]) != 0 && len(field.fallback) != 0) {
					return nil, fmt.Errorf("%s event needs %s", kind, key)
				}
				continue
			}
			value, err := normalizeEventValue(value, field.kind)
			if err != nil {
				return nil, fmt.Errorf("%s event %s: %w", kind, key, err)
			}
			payload[key] = value
		}
	}
	return payload, nil
}

func normalizeEventValue(value json.RawMessage, kind string) (json.RawMessage, error) {
	invalid := errors.New("invalid " + kind + " field")
	// Callers constructing raw events can bypass the JSON parser.
	switch kind {
	case "i", "integer", "b", "f", "d":
		if !json.Valid(value) {
			return nil, invalid
		}
	}
	if subtype, array := strings.CutPrefix(kind, "[]"); array {
		var list []json.RawMessage
		if json.Unmarshal(value, &list) != nil || list == nil {
			return nil, invalid
		}
		for _, item := range list {
			if _, err := normalizeEventValue(item, subtype); err != nil {
				return nil, invalid
			}
		}
		return value, nil
	}
	switch kind {
	case "o":
		if objectOrMissing(value) && len(value) > 0 {
			return value, nil
		}
	case "i":
		if parsed, ok := jsonInteger(value); ok {
			return fmt.Append(nil, parsed), nil
		}
	case "integer":
		if parsed, ok := exactJSONInteger(value); ok {
			return json.RawMessage(parsed), nil
		}
	case "b":
		if parsed, ok := jsonBool(value); ok {
			return fmt.Append(nil, parsed), nil
		}
	case "d":
		if parsed, ok := normalizeEventTime(value); ok {
			return jsonString(parsed), nil
		}
	case "f":
		if parsed, ok := jsonFloat(value); ok {
			return fmt.Append(nil, parsed), nil
		}
	default:
		var parsed *string
		if json.Unmarshal(value, &parsed) == nil && parsed != nil &&
			(kind == "s" || slices.Contains(strings.Split(kind, "|"), *parsed)) {
			return value, nil
		}
	}
	return nil, invalid
}

func eventDefaults(payload RawRecord, timestamp string, newRequestID func() string) RawRecord {
	fields := make(RawRecord, len(payload)+2)
	maps.Copy(fields, payload)
	if _, exists := fields["created_at"]; !exists {
		fields["created_at"] = jsonString(timestamp)
	}
	if _, exists := fields["request_id"]; !exists {
		fields["request_id"] = jsonString(newRequestID())
	}
	return fields
}

func requestID(uuid string) string {
	return strings.ReplaceAll(uuid, "-", "")
}

func encodeEvent(event Event, timestamp string) (RawRecord, error) {
	row, err := normalizeEvent(event.Type, event.Payload)
	if err != nil {
		return nil, err
	}
	if event.Type == "turn_result" {
		delete(row, "result")
	}
	row["role"], row["type"] = jsonString("event"), jsonString(event.Type)
	setOptionalText(row, "uuid", event.UUID, event.emptyUUID)
	setOptionalText(row, "parent_uuid", event.ParentUUID, event.emptyParent)
	setOptionalText(row, "unzip_last_uuid", event.UnzipLastUUID, event.emptyUnzip)
	if absent(row["ts"]) {
		if event.Timestamp != "" {
			timestamp = event.Timestamp
		}
		setText(row, "ts", timestamp)
	}
	return row, nil
}

func setText(row RawRecord, key, value string) {
	setOptionalText(row, key, value, false)
}

func setOptionalText(row RawRecord, key, value string, present bool) {
	if value == "" && !present {
		delete(row, key)
	} else {
		row[key] = jsonString(value)
	}
}
