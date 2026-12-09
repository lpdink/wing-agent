package conversation

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"unicode/utf8"
)

// RawRecord is one JSONL object. Nested values retain their original JSON.
// Treat the map and byte slices as read-only once passed to conversation.
type RawRecord map[string]json.RawMessage

var ErrUnknownEvent = errors.New("unknown history event type")

// ParseRecord parses one physical row. Storage controls the read boundary and
// can skip malformed and blank rows without imposing a maximum line length.
func ParseRecord(line []byte) (RawRecord, error) {
	var record RawRecord
	if !utf8.Valid(line) {
		return nil, errors.New("history record is not UTF-8")
	}
	if err := json.Unmarshal(line, &record); err != nil {
		return nil, err
	}
	if record == nil {
		return nil, errors.New("history record must be an object")
	}
	return record, nil
}

// EncodeRecord writes one canonical JSONL row without changing nested payloads.
func EncodeRecord(record RawRecord) ([]byte, error) {
	if record == nil {
		return nil, errors.New("history record must be an object")
	}
	var out bytes.Buffer
	encoder := json.NewEncoder(&out)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(canonicalRecord(record)); err != nil {
		return nil, err
	}
	return out.Bytes(), nil
}

func canonicalRecord(record RawRecord) RawRecord {
	canonical := withoutFields(record, "target")
	if textField(record, "role") == string(RoleAssistant) {
		delete(canonical, "content")
		delete(canonical, "reasoning_content")
		delete(canonical, "tool_calls")
	}
	return canonical
}

func withoutFields(record RawRecord, fields ...string) RawRecord {
	out := make(RawRecord, len(record))
	for key, value := range record {
		if !absent(value) {
			out[key] = value
		}
	}
	for _, key := range fields {
		delete(out, key)
	}
	return out
}

func absent(raw json.RawMessage) bool {
	return len(raw) == 0 || bytes.Equal(bytes.TrimSpace(raw), []byte("null"))
}

func textField(record RawRecord, key string) string {
	var text string
	_ = json.Unmarshal(record[key], &text)
	return text
}

func jsonString(value string) json.RawMessage {
	data, _ := json.Marshal(value)
	return data
}

// Node is a message or an event. Exactly one variant must be present.
type Node struct {
	Message *Message
	Event   *Event
}

// DecodeNode validates the typed chain view of a raw row. Unknown event types
// can be skipped by callers using errors.Is(err, ErrUnknownEvent).
func DecodeNode(record RawRecord) (Node, error) {
	if textField(record, "role") == "event" {
		event, err := decodeEvent(record)
		if err != nil {
			return Node{}, err
		}
		return Node{Event: &event}, nil
	}
	message, err := decodeMessage(record)
	if err != nil {
		return Node{}, err
	}
	return Node{Message: &message}, nil
}

// EncodeNode serializes a typed history node. timestamp is the caller's local
// ISO wall clock for a record that has no timestamp yet.
func EncodeNode(node Node, timestamp string) (RawRecord, error) {
	switch {
	case node.Message != nil && node.Event == nil:
		return encodeMessage(*node.Message, timestamp)
	case node.Message == nil && node.Event != nil:
		return encodeEvent(*node.Event, timestamp)
	default:
		return nil, errors.New("a history node must contain exactly one message or event")
	}
}

type messageRecord struct {
	UUID              *string        `json:"uuid,omitempty"`
	ParentUUID        *string        `json:"parent_uuid,omitempty"`
	UnzipLastUUID     *string        `json:"unzip_last_uuid,omitempty"`
	UsageBoundaryUUID *string        `json:"usage_boundary_uuid,omitempty"`
	Role              Role           `json:"role"`
	Timestamp         string         `json:"ts,omitempty"`
	Content           *string        `json:"content,omitempty"`
	Blocks            *[]blockRecord `json:"content_blocks,omitempty"`
	Media             []MediaRef     `json:"media,omitempty"`
	OriginSessionID   *string        `json:"origin_session_id,omitempty"`
	ToolCallID        *string        `json:"tool_call_id,omitempty"`
	ToolSuccess       *bool          `json:"tool_success,omitempty"`
	Usage             *Usage         `json:"usage,omitempty"`
	StopReason        *string        `json:"stop_reason,omitempty"`
	ToolCalls         []ToolCall     `json:"tool_calls,omitempty"`
}

type blockRecord struct {
	Type       BlockType       `json:"type"`
	Text       *string         `json:"text,omitempty"`
	Thinking   *string         `json:"thinking,omitempty"`
	Signature  *string         `json:"signature,omitempty"`
	Redacted   *bool           `json:"redacted,omitempty"`
	ID         *string         `json:"id,omitempty"`
	Name       *string         `json:"name,omitempty"`
	Input      json.RawMessage `json:"input,omitempty"`
	InputError *string         `json:"input_error,omitempty"`
}

func validRole(role Role) bool {
	return role == RoleSystem || role == RoleUser || role == RoleAssistant || role == RoleTool
}

func decodeMessage(raw RawRecord) (Message, error) {
	role := Role(textField(raw, "role"))
	if !validRole(role) {
		return Message{}, fmt.Errorf("invalid message role %q", role)
	}
	if role == RoleAssistant {
		for _, key := range []string{"content", "reasoning_content", "tool_calls"} {
			if _, exists := raw[key]; exists {
				return Message{}, fmt.Errorf("assistant record contains derived field %q", key)
			}
		}
	} else if !absent(raw["content_blocks"]) {
		return Message{}, errors.New("only assistant records may have content blocks")
	}
	var row messageRecord
	// Python accepts arbitrary flat content on read. Only text can be projected.
	fields := withoutFields(raw, "ts", "content")
	data, err := json.Marshal(fields)
	if err != nil {
		return Message{}, err
	}
	if err := json.Unmarshal(data, &row); err != nil {
		return Message{}, err
	}
	_ = json.Unmarshal(raw["content"], &row.Content)
	timestamp := textField(raw, "ts")
	if trimSpace(timestamp) == "" {
		timestamp = ""
	}
	message := Message{
		Role: role, Timestamp: timestamp, Content: row.Content, Media: row.Media,
		ToolSuccess: row.ToolSuccess, Usage: row.Usage, StopReason: row.StopReason,
		FlatToolCalls: row.ToolCalls,
	}
	message.UUID = optionalText(row.UUID, &message.emptyUUID)
	message.ParentUUID = optionalText(row.ParentUUID, &message.emptyParent)
	message.UnzipLastUUID = optionalText(row.UnzipLastUUID, &message.emptyUnzip)
	message.UsageBoundaryUUID = optionalText(row.UsageBoundaryUUID, &message.emptyBoundary)
	message.OriginSessionID = optionalText(row.OriginSessionID, &message.emptyOrigin)
	message.ToolCallID = optionalText(row.ToolCallID, &message.emptyToolCall)
	if row.Blocks != nil {
		message.Blocks = make([]Block, 0, len(*row.Blocks))
		for _, row := range *row.Blocks {
			block, err := row.block()
			if err != nil {
				return Message{}, err
			}
			message.Blocks = append(message.Blocks, block)
		}
	}
	return message, nil
}

func (row blockRecord) block() (Block, error) {
	switch row.Type {
	case BlockText:
		if row.Text != nil {
			return Block{Type: row.Type, Text: *row.Text}, nil
		}
	case BlockThinking:
		var block Block
		block.Type, block.Signature = row.Type, row.Signature
		if row.Thinking != nil {
			block.Thinking = *row.Thinking
		}
		if row.Redacted != nil {
			block.Redacted = *row.Redacted
		}
		return block, nil
	case BlockToolUse:
		if row.ID != nil && row.Name != nil && objectOrMissing(row.Input) {
			return Block{Type: row.Type, ID: *row.ID, Name: *row.Name, Input: toolArguments(row.Input), InputError: row.InputError}, nil
		}
	}
	return Block{}, fmt.Errorf("invalid %q content block", row.Type)
}

func objectOrMissing(raw json.RawMessage) bool {
	return len(raw) == 0 || (bytes.HasPrefix(bytes.TrimSpace(raw), []byte("{")) && json.Valid(raw))
}

func toolArguments(raw json.RawMessage) json.RawMessage {
	if len(raw) == 0 {
		return json.RawMessage(`{}`)
	}
	return raw
}

func optionalText(value *string, explicitEmpty *bool) string {
	if value == nil {
		return ""
	}
	*explicitEmpty = *value == ""
	return *value
}

func optionalField(value string, explicitEmpty bool) *string {
	if value != "" || explicitEmpty {
		return &value
	}
	return nil
}

func encodeMessage(message Message, timestamp string) (RawRecord, error) {
	if !validRole(message.Role) {
		return nil, fmt.Errorf("invalid message role %q", message.Role)
	}
	if message.Role == RoleAssistant && (message.Content != nil || len(message.FlatToolCalls) != 0) {
		return nil, errors.New("assistant history requires ordered blocks")
	}
	if message.Role != RoleAssistant && message.Blocks != nil {
		return nil, errors.New("only assistant records may have content blocks")
	}
	row := messageRecord{
		UUID: optionalField(message.UUID, message.emptyUUID), ParentUUID: optionalField(message.ParentUUID, message.emptyParent),
		UnzipLastUUID:     optionalField(message.UnzipLastUUID, message.emptyUnzip),
		UsageBoundaryUUID: optionalField(message.UsageBoundaryUUID, message.emptyBoundary),
		Role:              message.Role, Timestamp: message.Timestamp, Content: message.Content,
		Media: message.Media, OriginSessionID: optionalField(message.OriginSessionID, message.emptyOrigin),
		ToolCallID: optionalField(message.ToolCallID, message.emptyToolCall), ToolSuccess: message.ToolSuccess,
		Usage: message.Usage, StopReason: message.StopReason, ToolCalls: message.FlatToolCalls,
	}
	if row.Timestamp == "" {
		row.Timestamp = timestamp
	}
	if message.Blocks != nil {
		blocks := make([]blockRecord, 0, len(message.Blocks))
		for _, block := range message.Blocks {
			row := blockRecord{Type: block.Type}
			switch block.Type {
			case BlockText:
				row.Text = &block.Text
			case BlockThinking:
				row.Thinking, row.Signature, row.Redacted = &block.Thinking, block.Signature, &block.Redacted
			case BlockToolUse:
				if !objectOrMissing(block.Input) {
					return nil, errors.New("tool input must be a JSON object")
				}
				row.ID, row.Name, row.Input, row.InputError = &block.ID, &block.Name, toolArguments(block.Input), block.InputError
			default:
				return nil, fmt.Errorf("invalid content block type %q", block.Type)
			}
			blocks = append(blocks, row)
		}
		row.Blocks = &blocks
	}
	return marshalRecord(row)
}

func marshalRecord(value any) (RawRecord, error) {
	var data bytes.Buffer
	encoder := json.NewEncoder(&data)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		return nil, err
	}
	return ParseRecord(data.Bytes())
}
