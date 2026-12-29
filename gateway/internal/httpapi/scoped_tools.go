package httpapi

import (
	"encoding/json"
	"net/http"
)

// ScopedToolSpec is accepted only in a user message on the owning socket.
type ScopedToolSpec struct {
	Name        string          `json:"name"`
	Description string          `json:"description,omitempty"`
	InputSchema json.RawMessage `json:"input_schema"`
}

func (m *Message) decodeScopedTools(raw json.RawMessage, explicitRequest bool) error {
	if !m.Client.declared || !explicitRequest || m.OriginSessionID != nil || m.ToolCallID != nil {
		return &Error{Status: http.StatusBadRequest, Detail: "scoped_tools requires a direct WebSocket prompt with explicit client_id and request_id"}
	}
	if invalidUnicode(raw) || json.Unmarshal(raw, &m.ScopedTools) != nil || m.ScopedTools == nil {
		return &Error{Status: http.StatusBadRequest, Detail: "invalid scoped_tools list"}
	}
	return nil
}

type ToolCallCancel struct {
	Type   string `json:"type"`
	CallID string `json:"call_id"`
}

// CancelToolCall queues behind the request even if its send budget expired.
func (c *Client) CancelToolCall(id string) {
	frame := ToolCallCancel{Type: "tool_call_cancel", CallID: id}
	c.Enqueue(Event{Type: frame.Type, Value: frame})
}
