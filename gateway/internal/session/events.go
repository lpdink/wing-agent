package session

import (
	"encoding/json"
	"maps"
	"math"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
)

// SettingsChanged is a global event. Routing stays outside its public envelope.
func SettingsChanged(saved settings.SaveResult, exited bool) Event {
	return stampEvent(Event{Type: "settings_changed", Data: map[string]any{
		"changed": saved.Changed, "restart_required": saved.RestartRequired,
		"setup_mode_exited": exited, "fingerprint": saved.Fingerprint,
	}})
}

// Wire projects the same protocol envelope for live and recovered events.
func (e Event) Wire() conversation.RawRecord {
	if e.wire != nil {
		return maps.Clone(e.wire)
	}
	var fields map[string]any
	switch data := e.Data.(type) {
	case Input:
		fields = inputFields(data)
		if e.Type == "user_message_accepted" {
			delete(fields, "media")
		}
	case InputCommit:
		m := data.Message
		fields = map[string]any{"message_uuid": m.UUID, "ts": m.Timestamp, "content": m.Text(), "origin_request_ids": data.RequestIDs}
		fields["media"] = wireMedia(m.Media)
		if m.Sender != "" {
			fields["sender"] = m.Sender
		}
		if m.OriginSessionID != "" {
			fields["origin_session_id"] = m.OriginSessionID
		}
	case Question:
		fields = questionFields(data)
	case Answer:
		fields = questionFields(data.Question)
		fields["state"], fields["answer"] = data.State, data.Text
	case Result:
		fields = resultFields(e.Type, data)
	case Snapshot:
		fields = snapshotFields(e.Type, data, true)
	case rewindSyncSnapshot:
		fields = snapshotFields(e.Type, Snapshot(data), false)
	case []string:
		if data == nil {
			data = []string{}
		}
		key := "origin_request_ids"
		if e.Type == "interrupted" {
			key = "dropped_request_ids"
		}
		fields = map[string]any{key: data}
	case string:
		if e.Type == "error" {
			fields = map[string]any{"status_code": 500, "message": data}
		} else {
			fields = map[string]any{"content": data}
		}
	default:
		if data != nil {
			blob, err := json.Marshal(data)
			if err == nil {
				var raw conversation.RawRecord
				if json.Unmarshal(blob, &raw) == nil && raw != nil {
					return e.envelope(raw)
				}
			}
		}
	}
	raw := make(conversation.RawRecord, len(fields)+5)
	for key, val := range fields {
		encoded, err := json.Marshal(val)
		if err == nil && string(encoded) != "null" {
			raw[key] = encoded
		}
	}
	return e.envelope(raw)
}

func (e Event) envelope(raw conversation.RawRecord) conversation.RawRecord {
	if e.Type == "context_stats" && (len(raw["system_prompt_parts"]) == 0 || string(raw["system_prompt_parts"]) == "null") {
		raw["system_prompt_parts"] = json.RawMessage(`[]`)
	}
	for key, value := range map[string]string{
		"type": e.Type, "session_id": e.SessionID, "request_id": e.RequestID, "uuid": e.UUID, "created_at": e.CreatedAt,
	} {
		if value != "" {
			raw[key], _ = json.Marshal(value)
		}
	}
	return raw
}

func inputFields(in Input) map[string]any {
	fields := map[string]any{"content": in.Content, "origin_request_id": in.RequestID}
	fields["media"] = wireMedia(in.Media)
	if in.Sender != "" {
		fields["sender"] = in.Sender
	}
	if in.OriginSessionID != "" {
		fields["origin_session_id"] = in.OriginSessionID
	}
	return fields
}

func wireMedia(media []conversation.MediaRef) []conversation.ReplayMediaRef {
	refs := make([]conversation.ReplayMediaRef, 0, len(media))
	for _, ref := range media {
		refs = append(refs, conversation.ReplayMediaRef(ref))
	}
	return refs
}

func questionFields(question Question) map[string]any {
	return map[string]any{"tool_call_id": question.ToolCallID, "questions": question.Questions}
}

func resultFields(kind string, result Result) map[string]any {
	if kind == "done" {
		return nil
	}
	subtype := result.Subtype
	if subtype == "" {
		subtype = "success"
		if result.Err != nil {
			subtype = "error_during_execution"
		}
	}
	errors := result.Errors
	if errors == nil {
		errors = []string{}
		if result.Err != nil {
			errors = append(errors, result.Err.Error())
		}
	}
	return map[string]any{"subtype": subtype, "is_error": result.Err != nil, "result": result.Text,
		"num_turns": result.Rounds, "duration_ms": result.DurationMS, "usage": turnUsage(result.Usage), "errors": errors}
}

func turnUsage(usage conversation.Usage) map[string]json.Number {
	return map[string]json.Number{"input_tokens": usage.PromptTokenCount(), "output_tokens": usage.CompletionTokenCount(), "cached_tokens": usage.CachedTokenCount()}
}

// AgentInfo is the configuration display used by get, info and sync.
func (snapshot Snapshot) AgentInfo() map[string]any {
	exec := snapshot.Execution
	tools := make([]string, 0)
	for _, tool := range exec.Tools.Declarations() {
		tools = append(tools, tool.Name)
	}
	return map[string]any{
		"model_name": exec.Model.Name, "model_id": nonempty(exec.Model.ID), "provider_name": exec.Model.ProviderName,
		"model_display_name": exec.Model.Spec.DisplayName, "system_prompt": nonempty(exec.System.Compose().Text()),
		"tools": tools, "workspace": snapshot.Metadata.Workspace, "skills": snapshot.Skills, "rules": snapshot.Rules,
	}
}

func nonempty(value string) *string {
	if value == "" {
		return nil
	}
	return &value
}

func snapshotFields(kind string, snap Snapshot, includeAgent bool) map[string]any {
	switch kind {
	case "session_init":
		agent := snap.AgentInfo()
		mode := "default"
		if snap.Execution.Yolo {
			mode = "bypassPermissions"
		}
		return map[string]any{"tools": agent["tools"], "model": snap.Execution.Model.Name, "permission_mode": mode, "cwd": snap.Execution.WorkDir}
	case "context_stats":
		window := int64(0)
		if snap.Execution.Limits != nil {
			window = snap.Execution.Limits.WindowTokens
		}

		return map[string]any{"message_count": snap.Stats.MessageCount, "total_tokens": snap.Stats.Tokens,
			"context_window_tokens": window, "system_prompt_parts": []string{}}
	}
	pending := make([]map[string]any, 0, len(snap.Pending))
	for _, input := range snap.Pending {
		fields := inputFields(input)
		if input.OriginSessionID == "" {
			fields["origin_session_id"] = nil
		}
		pending = append(pending, fields)
	}
	tools := snap.UncommittedTools
	if tools == nil {
		tools = []PendingTool{}
	}
	fields := map[string]any{"messages": snap.Replay, "events": snap.Events, "pending_user_messages": pending,
		"status": snap.Status, "usage": snap.Metadata.Usage,
		"uncommitted_tools": tools, "tool_execution_timings": snap.ToolTimings}
	if includeAgent {
		fields["agent"], fields["name"] = snap.AgentInfo(), snap.Metadata.SessionName
	}
	if len(snap.Uncommitted) != 0 {
		msg := conversation.Message{Role: conversation.RoleAssistant, Blocks: snap.Uncommitted}
		fields["uncommitted"] = conversation.ProjectMessage(msg)
	}
	if snap.TurnStartedAt != nil {
		fields["turn_started_at"] = snap.TurnStartedAt.UTC().Format("2006-01-02T15:04:05.000000+00:00")
	}
	if snap.Draft != nil {
		fields["draft"] = snap.Draft
	}
	return fields
}

func (st *state) recordLLMUsage(prompt, completion, cached, duration int64) {
	m := st.managed
	usage := value(m.metadata.Usage)
	usage.LLMCalls = addUsage(usage.LLMCalls, 1)
	usage.PromptTokens = addUsage(usage.PromptTokens, prompt)
	usage.CompletionTokens = addUsage(usage.CompletionTokens, completion)
	usage.CachedTokens = addUsage(usage.CachedTokens, cached)
	usage.LLMTimeMS = addUsage(usage.LLMTimeMS, duration)
	m.metadata.Usage = &usage
	st.usageDirty = true
	if time.Since(st.lastUsageFlush) >= 10*time.Second {
		st.flush()
	}
}

func (st *state) recordUsage(e Event) {
	m := st.managed
	usage := value(m.metadata.Usage)
	var wire conversation.RawRecord
	number := func(key string) int64 {
		var value int64
		if err := json.Unmarshal(wire[key], &value); err != nil {
			return 0
		}
		return value
	}
	switch e.Type {
	case "user_message_accepted":
		usage.UserMessages = addUsage(usage.UserMessages, 1)
		if input, ok := e.Data.(Input); ok && input.Sender == conversation.SenderUser {
			usage.HumanMessages = addUsage(usage.HumanMessages, 1)
		}
	case "llm_call_metrics":
		wire = e.Wire()
		st.recordLLMUsage(number("prompt_tokens"), number("completion_tokens"), number("cached_tokens"), number("duration_ms"))
		return
	case "tool_call_result":
		wire = e.Wire()
		if _, ok := wire["duration_ms"]; !ok {
			return
		}
		usage.ToolCalls = addUsage(usage.ToolCalls, 1)
		usage.ToolTimeMS = addUsage(usage.ToolTimeMS, number("duration_ms"))
	case "turn_result":
		wire = e.Wire()
		var subtype string
		_ = json.Unmarshal(wire["subtype"], &subtype)
		m.metadata.LastTurnEnd, m.metadata.LastTurnSubtype = ptr(e.CreatedAt), nonempty(subtype)
		usage.Turns = addUsage(usage.Turns, 1)
	default:
		return
	}
	m.metadata.Usage = &usage
	st.usageDirty = true
	if e.Type == "turn_result" || time.Since(st.lastUsageFlush) >= 10*time.Second {
		st.flush()
	}
}

// addUsage keeps the persisted int64 aggregate monotonic on large inputs.
func addUsage(total, delta int64) int64 {
	if delta <= 0 {
		return total
	}
	if total > math.MaxInt64-delta {
		return math.MaxInt64
	}
	return total + delta
}
