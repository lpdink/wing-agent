package conversation

import "encoding/json"

// TurnResult is the annotation carried by the last user or assistant message
// of a completed turn in the replay payload.
type TurnResult struct {
	IsError    bool  `json:"is_error"`
	DurationMS int64 `json:"duration_ms"`
}

type ReplayToolCall struct {
	ID        string          `json:"id"`
	Name      string          `json:"name"`
	Arguments json.RawMessage `json:"arguments"`
}

type ReplayMediaRef struct {
	ID     string  `json:"id"`
	MIME   string  `json:"mime"`
	Bytes  int64   `json:"bytes"`
	Width  int64   `json:"width"`
	Height int64   `json:"height"`
	Name   *string `json:"name"`
}

// ReplayMessage is the common wire view of committed and partial messages.
type ReplayMessage struct {
	Role            Role             `json:"role"`
	Content         string           `json:"content"`
	UUID            *string          `json:"uuid"`
	Timestamp       string           `json:"ts,omitempty"`
	Reasoning       string           `json:"reasoning_content,omitempty"`
	ToolCalls       []ReplayToolCall `json:"tool_calls,omitempty"`
	ToolCallID      string           `json:"tool_call_id,omitempty"`
	ToolSuccess     *bool            `json:"tool_success,omitempty"`
	Sender          MessageSender    `json:"sender,omitempty"`
	Media           []ReplayMediaRef `json:"media,omitempty"`
	OriginSessionID *string          `json:"origin_session_id,omitempty"`
	TurnResult      *TurnResult      `json:"turn_result,omitempty"`
}

func ProjectMessage(message Message) ReplayMessage {
	out := ReplayMessage{
		Role: message.Role, Content: message.Text(), UUID: optionalField(message.UUID, message.emptyUUID),
		Timestamp: message.Timestamp, Reasoning: message.Reasoning(), ToolCallID: message.ToolCallID,
		OriginSessionID: optionalField(message.OriginSessionID, message.emptyOrigin), Sender: message.Sender,
	}
	if message.Role == RoleTool {
		out.ToolSuccess = message.ToolSuccess
	}
	for _, call := range message.ToolCalls() {
		out.ToolCalls = append(out.ToolCalls, ReplayToolCall{call.ID, call.Name, call.Arguments})
	}
	for _, ref := range message.Media {
		out.Media = append(out.Media, ReplayMediaRef(ref))
	}
	return out
}

// Replay projects confirmed messages and fact events at the session's current
// subscription cut. The waiter IDs come from the same cut.
func (chain *Chain) Replay(pendingAskIDs map[string]bool) ([]ReplayMessage, []RawRecord) {
	messages := make([]ReplayMessage, 0)
	events := make([]RawRecord, 0)
	lastAsk := make(map[string]int, len(pendingAskIDs))
	for i, node := range chain.active {
		if node.Event != nil && node.Event.Type == "ask" {
			lastAsk[textField(node.Event.Payload, "tool_call_id")] = i
		}
	}
	anchor := -1
	for i, node := range chain.active {
		if node.Message != nil {
			messages = append(messages, ProjectMessage(*node.Message))
			if node.Message.Role == RoleUser || node.Message.Role == RoleAssistant {
				anchor = len(messages) - 1
			}
			continue
		}
		event := node.Event
		switch event.Type {
		case "turn_result":
			if anchor >= 0 {
				var result TurnResult
				_ = json.Unmarshal(event.Payload["is_error"], &result.IsError)
				_ = json.Unmarshal(event.Payload["duration_ms"], &result.DurationMS)
				messages[anchor].TurnResult = &result
			}
			anchor = -1
		case "interrupted":
			anchor = -1
		}
		if !replaysEvent(event.Type) {
			continue
		}
		if event.Type == "ask" {
			id := textField(event.Payload, "tool_call_id")
			if !pendingAskIDs[id] || lastAsk[id] != i {
				continue
			}
		}
		if wire, err := event.Wire(); err == nil {
			events = append(events, wire)
		}
	}
	return messages, events
}

// Wire projects a live or recovered event to the public protocol envelope.
func (event Event) Wire() (RawRecord, error) {
	row, err := normalizeEvent(event.Type, event.Payload)
	if err != nil {
		return nil, err
	}
	row["type"] = jsonString(event.Type)
	setOptionalText(row, "uuid", event.UUID, event.emptyUUID)
	return row, nil
}
