package conversation

import (
	"bytes"
	"encoding/json"
	"encoding/json/jsontext"
	"errors"
	"fmt"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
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
	if !jsontext.Value(out.Bytes()).IsValid(jsontext.AllowDuplicateNames(true)) {
		return nil, errors.New("invalid Unicode in history record")
	}
	return out.Bytes(), nil
}

func canonicalRecord(record RawRecord) RawRecord {
	canonical := withoutFields(record)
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
	Sender            *MessageSender `json:"sender,omitempty"`
	ModelName         *string        `json:"model_name,omitempty"`
	Workspace         *string        `json:"workspace,omitempty"`
	ToolCallID        *string        `json:"tool_call_id,omitempty"`
	ToolSuccess       *bool          `json:"tool_success,omitempty"`
	Usage             *usageRecord   `json:"usage,omitempty"`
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
	// Older records may contain non-text flat content. Only text can be projected.
	fields := withoutFields(raw, "ts", "content", "content_blocks", "media", "usage", "tool_calls", "tool_success")
	data, err := json.Marshal(fields)
	if err != nil {
		return Message{}, err
	}
	if err := json.Unmarshal(data, &row); err != nil {
		return Message{}, err
	}
	_ = json.Unmarshal(raw["content"], &row.Content)
	if !absent(raw["tool_success"]) {
		flag, ok := jsonBool(raw["tool_success"])
		if !ok {
			return Message{}, errors.New("invalid tool_success field")
		}
		row.ToolSuccess = &flag
	}
	row.Media, err = decodeMedia(raw["media"])
	if err != nil {
		return Message{}, err
	}
	usage, err := decodeUsage(raw["usage"])
	if err != nil {
		return Message{}, err
	}
	row.ToolCalls, err = decodeFlatToolCalls(raw["tool_calls"])
	if err != nil {
		return Message{}, err
	}
	timestamp := textField(raw, "ts")
	if trimSpace(timestamp) == "" {
		timestamp = ""
	}
	message := Message{
		Role: role, Timestamp: timestamp, Content: row.Content, Media: row.Media,
		ToolSuccess: row.ToolSuccess, Usage: usage, StopReason: row.StopReason,
		FlatToolCalls: row.ToolCalls, ModelName: row.ModelName, Workspace: row.Workspace,
	}
	message.UUID = optionalText(row.UUID, &message.emptyUUID)
	message.ParentUUID = optionalText(row.ParentUUID, &message.emptyParent)
	message.UnzipLastUUID = optionalText(row.UnzipLastUUID, &message.emptyUnzip)
	message.UsageBoundaryUUID = optionalText(row.UsageBoundaryUUID, &message.emptyBoundary)
	message.OriginSessionID = optionalText(row.OriginSessionID, &message.emptyOrigin)
	if row.Sender != nil {
		if role != RoleUser || !row.Sender.Valid() {
			return Message{}, fmt.Errorf("invalid sender %q for %s message", *row.Sender, role)
		}
		message.Sender = *row.Sender
	}
	message.ToolCallID = optionalText(row.ToolCallID, &message.emptyToolCall)
	if !absent(raw["content_blocks"]) {
		var blocks []RawRecord
		if err := json.Unmarshal(raw["content_blocks"], &blocks); err != nil {
			return Message{}, err
		}
		message.Blocks = make([]Block, 0, len(blocks))
		for _, raw := range blocks {
			block, err := decodeBlock(raw)
			if err != nil {
				return Message{}, err
			}
			message.Blocks = append(message.Blocks, block)
		}
	}
	return message, nil
}

func decodeBlock(raw RawRecord) (Block, error) {
	kind := BlockType(textField(raw, "type"))
	var block Block
	block.Type = kind
	switch kind {
	case BlockText:
		if !absent(raw["text"]) && json.Unmarshal(raw["text"], &block.Text) == nil {
			return block, nil
		}
	case BlockThinking:
		if value, ok := raw["thinking"]; ok {
			if absent(value) || json.Unmarshal(value, &block.Thinking) != nil {
				break
			}
		}
		if signature := raw["signature"]; len(signature) != 0 && json.Unmarshal(signature, &block.Signature) != nil {
			break
		}
		if value, ok := raw["redacted"]; ok {
			redacted, valid := jsonBool(value)
			if !valid {
				break
			}
			block.Redacted = redacted
		}
		return block, nil
	case BlockToolUse:
		if !absent(raw["id"]) && json.Unmarshal(raw["id"], &block.ID) == nil &&
			!absent(raw["name"]) && json.Unmarshal(raw["name"], &block.Name) == nil {
			if value := raw["input_error"]; len(value) != 0 && json.Unmarshal(value, &block.InputError) != nil {
				break
			}
			input, err := wirejson.Object(toolArguments(raw["input"]))
			if err != nil {
				return Block{}, err
			}
			block.Input = input
			return block, nil
		}
	}
	return Block{}, fmt.Errorf("invalid %q content block", kind)
}

func decodeMedia(value json.RawMessage) ([]MediaRef, error) {
	if absent(value) {
		return nil, nil
	}
	var rows []RawRecord
	if err := json.Unmarshal(value, &rows); err != nil {
		return nil, err
	}
	var refs []MediaRef
	for _, row := range rows {
		var ref MediaRef
		if absent(row["id"]) || json.Unmarshal(row["id"], &ref.ID) != nil ||
			absent(row["mime"]) || json.Unmarshal(row["mime"], &ref.MIME) != nil {
			return nil, errors.New("media reference needs id and mime")
		}
		for key, dst := range map[string]*int64{"bytes": &ref.Bytes, "width": &ref.Width, "height": &ref.Height} {
			number, ok := jsonInteger(row[key])
			if !ok {
				return nil, fmt.Errorf("media reference needs %s", key)
			}
			*dst = number
		}
		if name := row["name"]; len(name) != 0 {
			if err := json.Unmarshal(name, &ref.Name); err != nil {
				return nil, err
			}
			if err := validateMediaName(ref.Name); err != nil {
				return nil, err
			}
		}
		refs = append(refs, ref)
	}
	return refs, nil
}

func decodeFlatToolCalls(value json.RawMessage) ([]ToolCall, error) {
	if absent(value) {
		return nil, nil
	}
	var rows []RawRecord
	if err := json.Unmarshal(value, &rows); err != nil {
		return nil, err
	}
	var calls []ToolCall
	for _, row := range rows {
		var call ToolCall
		if absent(row["id"]) || json.Unmarshal(row["id"], &call.ID) != nil ||
			absent(row["name"]) || json.Unmarshal(row["name"], &call.Name) != nil ||
			absent(row["arguments"]) {
			return nil, errors.New("flat tool call needs id, name and an arguments object")
		}
		args, err := wirejson.Object(row["arguments"])
		if err != nil {
			return nil, err
		}
		call.Arguments = args
		if value := row["arguments_error"]; len(value) != 0 && json.Unmarshal(value, &call.ArgumentsError) != nil {
			return nil, errors.New("invalid arguments_error")
		}
		calls = append(calls, call)
	}
	return calls, nil
}

type usageRecord struct {
	PromptTokens     json.Number `json:"prompt_tokens"`
	CompletionTokens json.Number `json:"completion_tokens"`
	CachedTokens     json.Number `json:"cached_tokens"`
	FirstChunkRTMS   float64     `json:"first_chunk_rt_ms"`
	TokensPerSecond  float64     `json:"tokens_per_sec"`
	Model            string      `json:"model"`
	RequestID        string      `json:"request_id"`
	StopReason       *string     `json:"stop_reason,omitempty"`
}

func encodeUsage(usage *Usage) *usageRecord {
	if usage == nil {
		return nil
	}
	return &usageRecord{
		PromptTokens: usage.PromptTokenCount(), CompletionTokens: usage.CompletionTokenCount(), CachedTokens: usage.CachedTokenCount(),
		FirstChunkRTMS: usage.FirstChunkRTMS, TokensPerSecond: usage.TokensPerSecond,
		Model: usage.Model, RequestID: usage.RequestID, StopReason: usage.StopReason,
	}
}

func decodeUsage(value json.RawMessage) (*Usage, error) {
	if absent(value) {
		return nil, nil
	}
	var row RawRecord
	if err := json.Unmarshal(value, &row); err != nil {
		return nil, err
	}
	var usage Usage
	var counts [3]json.Number
	for index, key := range [3]string{"prompt_tokens", "completion_tokens", "cached_tokens"} {
		if raw, exists := row[key]; exists {
			number, ok := exactJSONInteger(raw)
			if !ok {
				return nil, fmt.Errorf("invalid usage field %s", key)
			}
			counts[index] = number
		}
	}
	usage.SetTokenCounts(counts[0], counts[1], counts[2])
	for key, dst := range map[string]*float64{"first_chunk_rt_ms": &usage.FirstChunkRTMS, "tokens_per_sec": &usage.TokensPerSecond} {
		// The history reader converts old non-finite timings to null. Missing
		// timings do not invalidate the message, its links or its token counts.
		if raw := row[key]; !absent(raw) {
			value, ok := jsonFloat(raw)
			if !ok {
				return nil, fmt.Errorf("invalid usage field %s", key)
			}
			*dst = value
		}
	}
	for key, dst := range map[string]*string{"model": &usage.Model, "request_id": &usage.RequestID} {
		if raw, exists := row[key]; exists && (absent(raw) || json.Unmarshal(raw, dst) != nil) {
			return nil, fmt.Errorf("invalid usage field %s", key)
		}
	}
	if raw, exists := row["stop_reason"]; exists && json.Unmarshal(raw, &usage.StopReason) != nil {
		return nil, errors.New("invalid usage stop_reason")
	}
	return &usage, nil
}

func objectOrMissing(raw json.RawMessage) bool {
	return len(raw) == 0 || (jsontext.Value(raw).Kind() == '{' && jsontext.Value(raw).IsValid(jsontext.AllowDuplicateNames(true)))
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

func validateMessage(message Message) error {
	if !validRole(message.Role) {
		return fmt.Errorf("invalid message role %q", message.Role)
	}
	if message.Sender != "" && (message.Role != RoleUser || !message.Sender.Valid()) {
		return fmt.Errorf("invalid sender %q for %s message", message.Sender, message.Role)
	}
	if message.Role == RoleAssistant && (message.Content != nil || len(message.FlatToolCalls) != 0) {
		return errors.New("assistant history requires ordered blocks")
	}
	if message.Role != RoleAssistant && message.Blocks != nil {
		return errors.New("only assistant records may have content blocks")
	}
	for _, media := range message.Media {
		if err := validateMediaName(media.Name); err != nil {
			return err
		}
	}
	for _, call := range message.FlatToolCalls {
		if absent(call.Arguments) || !objectOrMissing(call.Arguments) {
			return errors.New("flat tool arguments must be a JSON object")
		}
	}
	for _, block := range message.Blocks {
		switch block.Type {
		case BlockText, BlockThinking:
		case BlockToolUse:
			if !objectOrMissing(block.Input) {
				return errors.New("tool input must be a JSON object")
			}
		default:
			return fmt.Errorf("invalid content block type %q", block.Type)
		}
	}
	if usage := message.Usage; usage != nil && (!finite(usage.FirstChunkRTMS) || !finite(usage.TokensPerSecond)) {
		return errors.New("usage times must be finite")
	}
	return nil
}

func validateMediaName(name *string) error {
	if name != nil && utf8.RuneCountInString(*name) > 255 {
		return errors.New("media reference name exceeds 255 characters")
	}
	return nil
}

func encodeMessage(message Message, timestamp string) (RawRecord, error) {
	if err := validateMessage(message); err != nil {
		return nil, err
	}
	row := messageRecord{
		UUID: optionalField(message.UUID, message.emptyUUID), ParentUUID: optionalField(message.ParentUUID, message.emptyParent),
		UnzipLastUUID:     optionalField(message.UnzipLastUUID, message.emptyUnzip),
		UsageBoundaryUUID: optionalField(message.UsageBoundaryUUID, message.emptyBoundary),
		Role:              message.Role, Timestamp: message.Timestamp, Content: message.Content,
		Media: message.Media, OriginSessionID: optionalField(message.OriginSessionID, message.emptyOrigin),
		ToolCallID: optionalField(message.ToolCallID, message.emptyToolCall), ToolSuccess: message.ToolSuccess,
		Usage: encodeUsage(message.Usage), ModelName: message.ModelName, Workspace: message.Workspace, StopReason: message.StopReason, ToolCalls: message.FlatToolCalls,
	}
	if message.Sender != "" {
		row.Sender = &message.Sender
	}
	if trimSpace(row.Timestamp) == "" {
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
				row.ID, row.Name, row.Input, row.InputError = &block.ID, &block.Name, toolArguments(block.Input), block.InputError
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
