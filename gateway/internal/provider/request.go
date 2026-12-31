package provider

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"encoding/json/jsontext"
	"fmt"
	"maps"
	"net/http"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
)

type ImageDelivery string

const (
	Inline   ImageDelivery = "inline"
	Followup ImageDelivery = "followup"
)

// MediaAccess is scoped to the calling session. Missing bytes degrade to text.
type MediaAccess struct {
	Read func(context.Context, string) ([]byte, error)
	Path func(context.Context, string) (string, error)
}

// Call carries an immutable request snapshot for the duration of Generate.
// Tools are full OpenAI function declarations in caller-provided order. Vision
// is the capability of the outbound model name in the selected configuration.
type Call struct {
	Model           string
	Messages        []conversation.Message
	Tools           []json.RawMessage
	Stream          bool
	SessionID       string
	Thinking        *bool
	ReasoningEffort *string
	Vision          bool
	Media           MediaAccess
	MediaPolicy     *media.Policy
	ProbeCache      bool
	CacheParts      []CacheSegment
	Accumulator     *Accumulator
}

// PreparedRequest is an upstream request with the optional cache observation.
type PreparedRequest struct {
	URL           string
	Headers       http.Header
	Body          []byte
	CacheSegments []CacheSegment
}

type object map[string]any

func value[T any](ptr *T) (result T) {
	if ptr != nil {
		return *ptr
	}
	return result
}

// jsonTruthy uses the config and wire conventions for optional JSON values.
func jsonTruthy(raw json.RawMessage) bool {
	if len(raw) == 0 {
		return false
	}
	var parsed any
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	if decoder.Decode(&parsed) != nil {
		return false
	}
	switch v := parsed.(type) {
	case nil:
		return false
	case bool:
		return v
	case string:
		return v != ""
	case json.Number:
		return wirejson.Nonzero(v.String())
	case []any:
		return len(v) != 0
	case map[string]any:
		return len(v) != 0
	default:
		return false
	}
}

// ConfiguredThinking reads the effective provider baseline without building a client.
func ConfiguredThinking(protocol Protocol, extra map[string]json.RawMessage) bool {
	if protocol == Anthropic {
		enabled, _ := anthropicThinking(extra["thinking"])
		return enabled
	}
	value, set := extra["enable_thinking"]
	return !set || jsonTruthy(value)
}

// Extension keys such as "Type" must not participate in the protocol mode.
func anthropicThinking(raw json.RawMessage) (enabled, hasBudget bool) {
	var fields map[string]json.RawMessage
	_ = json.Unmarshal(raw, &fields)
	var mode string
	_ = json.Unmarshal(fields["type"], &mode)
	_, hasBudget = fields["budget_tokens"]
	return mode == "enabled", hasBudget
}

// New validates and deduplicates extra_body. Preserve the order and numeric
// tokens of extensions. A nil override only strips the disabled budget.
func overrideThinking(raw json.RawMessage, override *bool, hasBudget bool) json.RawMessage {
	out := []byte{'{'}
	appendField := func(name string, data []byte) {
		if len(out) > 1 {
			out = append(out, ',')
		}
		out, _ = jsontext.AppendQuote(out, name)
		out = append(out, ':')
		out = append(out, data...)
	}
	enabled := value(override)
	mode := []byte(`"disabled"`)
	if enabled {
		mode = []byte(`"enabled"`)
	}
	var hasType bool
	dec := jsontext.NewDecoder(bytes.NewReader(raw))
	if dec.PeekKind() == '{' {
		_, _ = dec.ReadToken()
		for dec.PeekKind() == jsontext.KindString {
			key, _ := dec.ReadToken()
			name := key.String()
			data, _ := dec.ReadValue()
			switch {
			case name == "budget_tokens" && !enabled:
				continue
			case name == "type" && override != nil:
				hasType = true
				data = mode
			}
			appendField(name, data)
		}
	}
	if !hasType && override != nil {
		appendField("type", mode)
	}
	if !hasBudget && enabled {
		appendField("budget_tokens", []byte(`4096`))
	}
	return append(out, '}')
}

func (api chatAPI) applyThinking(body object, enabled bool) {
	switch api {
	case openAIChat:
		// Chat Completions exposes model-specific effort only.
		return
	case deepSeekChat:
		if _, explicit := body["thinking"]; explicit {
			return
		}
		mode := "disabled"
		if enabled {
			mode = "enabled"
		}
		body["thinking"] = object{"type": mode}
	case compatibleChat:
		body["enable_thinking"] = enabled
	}
}

func textPart(text string) object { return object{"type": "text", "text": text} }
func cacheControl() object        { return object{"type": "ephemeral"} }

// BuildRequest projects one full request, including any session media reads.
func (m *Min) BuildRequest(ctx context.Context, call Call) (PreparedRequest, error) {
	var prepared PreparedRequest
	messages, system, history, err := m.projectMessages(ctx, call)
	if err != nil {
		return prepared, err
	}
	if err := ctx.Err(); err != nil {
		return prepared, err
	}
	body := object{"model": call.Model, "messages": messages, "stream": call.Stream}
	anthropic := m.config.Protocol == Anthropic
	if anthropic {
		body["max_tokens"] = m.config.MaxTokens
		if system != "" {
			if m.addCacheControl {
				body["system"] = []object{{"type": "text", "text": system, "cache_control": cacheControl()}}
			} else {
				body["system"] = system
			}
		}
	} else if call.Stream {
		body["stream_options"] = object{"include_usage": true}
	}
	var toolSegments []CacheSegment
	if len(call.Tools) > 0 {
		tools := make([]any, 0, len(call.Tools))
		for i, raw := range call.Tools {
			tool, name, err := projectTool(raw, anthropic)
			if err != nil {
				return prepared, fmt.Errorf("tool declaration %d: %w", i, err)
			}
			tools = append(tools, tool)
			if call.ProbeCache {
				toolSegments, err = objectSegment(toolSegments, cache.ToolLabel(name), tool)
				if err != nil {
					return prepared, err
				}
			}
		}
		body["tools"] = tools
	}
	for key, raw := range m.extra {
		if _, present := body[key]; !present {
			body[key] = raw
		}
	}
	headers := m.headers.Clone()
	if anthropic {
		raw := m.extra["thinking"]
		enabled, hasBudget := anthropicThinking(raw)
		if call.Thinking != nil {
			enabled = *call.Thinking
		}
		if call.Thinking != nil || !enabled && hasBudget {
			body["thinking"] = overrideThinking(raw, call.Thinking, hasBudget)
		}
		if enabled {
			headers.Set("anthropic-beta", "interleaved-thinking-2025-05-14")
		}
	} else {
		if call.Thinking != nil {
			m.chatAPI.applyThinking(body, *call.Thinking)
		}
		effort := m.config.ReasoningEffort
		if call.ReasoningEffort != nil {
			effort = *call.ReasoningEffort
		}
		if effort != "" {
			body["reasoning_effort"] = effort
		}
		if m.addPromptCacheKey && call.SessionID != "" {
			body["prompt_cache_key"] = call.SessionID
		}
	}
	if m.addCacheControl {
		markLastCacheControl(messages)
	}
	if call.ProbeCache {
		systemPart, err := m.systemSegment(body, messages, len(toolSegments) != 0)
		if err != nil {
			return prepared, err
		}
		segments := make([]CacheSegment, 0, len(call.CacheParts)+1+len(toolSegments)+len(history))
		segments = append(segments, cloneSegments(call.CacheParts)...)
		segments = append(segments, systemPart)
		segments = append(segments, toolSegments...)
		prepared.CacheSegments = append(segments, history...)
	}
	encoded, err := wirejson.Marshal(body)
	if err != nil {
		return PreparedRequest{}, err
	}
	prepared.URL, prepared.Headers, prepared.Body = m.endpoint, headers, encoded
	return prepared, nil
}

func projectTool(raw json.RawMessage, anthropic bool) (any, string, error) {
	raw, err := wirejson.Object(raw)
	if err != nil {
		return nil, "", err
	}
	var declaration struct {
		Function *struct {
			Name        string
			Description json.RawMessage
			Parameters  json.RawMessage
		}
	}
	if err := json.Unmarshal(raw, &declaration); err != nil {
		return nil, "", err
	}
	if declaration.Function == nil {
		return nil, "", fmt.Errorf("missing function definition")
	}
	fn := declaration.Function
	if !anthropic {
		return raw, fn.Name, nil
	}
	if len(fn.Description) == 0 {
		fn.Description = json.RawMessage(`""`)
	}
	if len(fn.Parameters) == 0 {
		fn.Parameters = json.RawMessage(`{"type":"object","properties":{}}`)
	}
	return object{"name": fn.Name, "description": fn.Description, "input_schema": fn.Parameters}, fn.Name, nil
}

const (
	followupGuide = "Images read by the preceding tool results are attached below."
	unavailable   = "(image unavailable: stored image bytes could not be read; re-read the file to attach it again)"
)

type imageEncoding struct {
	data string
	ok   bool
}

func (m *Min) projectMessages(ctx context.Context, call Call) (messages []object, system string, history []CacheSegment, err error) {
	policy := media.DefaultPolicy()
	if call.MediaPolicy != nil {
		policy = *call.MediaPolicy
	}
	plans := media.Plan(call.Messages, policy, call.Vision, m.config.ImageMaxBytes)
	images := make(map[string]imageEncoding)
	messages = make([]object, 0, len(call.Messages))
	anthropic := m.config.Protocol == Anthropic
	followup := m.config.ImageDelivery == Followup
	type followupTool struct {
		index  int
		wire   object
		images []object
	}
	var pending []followupTool
	var systems []string
	appendWire := func(wire object) {
		if anthropic && len(messages) > 0 {
			previous := messages[len(messages)-1]
			if previous["role"] == wire["role"] {
				previous["content"] = append(previous["content"].([]object), wire["content"].([]object)...)
				return
			}
		}
		messages = append(messages, wire)
	}
	// Fingerprint each message and its own delivered images before merging roles.
	emit := func(msg *conversation.Message, wire object, delivered []object) error {
		if call.ProbeCache && msg.Role != conversation.RoleSystem {
			var observed any = wire
			if len(delivered) != 0 {
				observed = []any{wire, followupGuide, delivered}
			}
			history, err = objectSegment(history, cache.HistoryLabel(msg.UUID, string(msg.Role)), observed)
			if err != nil {
				return err
			}
		}
		appendWire(wire)
		return nil
	}
	// Only images which survived the budget and the storage read participate.
	flush := func() error {
		groups := 0
		for _, tool := range pending {
			if len(tool.images) != 0 {
				groups++
			}
		}
		var parts []object
		for _, tool := range pending {
			msg := &call.Messages[tool.index]
			start := len(parts)
			if len(tool.images) != 0 {
				if groups > 1 {
					parts = append(parts, textPart(fmt.Sprintf("Images for tool call %q", msg.ToolCallID)))
				}
				parts = append(parts, tool.images...)
			}
			if err := emit(msg, tool.wire, parts[start:]); err != nil {
				return err
			}
		}
		if len(parts) > 0 {
			appendWire(object{"role": conversation.RoleUser, "content": append([]object{textPart(followupGuide)}, parts...)})
		}
		pending = nil
		return nil
	}
	for index, msg := range call.Messages {
		if ctx.Err() != nil {
			break
		}
		if anthropic && msg.Role == conversation.RoleSystem {
			if text := value(msg.Content); text != "" {
				systems = append(systems, text)
			}
			continue
		}
		if msg.Role != conversation.RoleTool && len(pending) > 0 {
			if err := flush(); err != nil {
				return nil, "", nil, err
			}
		}
		var extra, delivered []object
		for len(plans) > 0 && plans[0].MessageIndex == index {
			plan := plans[0]
			plans = plans[1:]
			part, image := projectImage(ctx, call.Media, msg.Role, plan, images, anthropic)
			if followup && msg.Role == conversation.RoleTool && image {
				delivered = append(delivered, part)
			} else {
				extra = append(extra, part)
			}
		}
		var wire object
		if anthropic {
			wire, err = anthropicMessage(msg, extra)
		} else {
			wire, err = m.openAIMessage(msg, extra)
		}
		if err != nil {
			return nil, "", nil, fmt.Errorf("message %d: %w", index, err)
		}
		if wire == nil {
			continue
		}
		if len(delivered) != 0 || len(pending) != 0 {
			pending = append(pending, followupTool{index: index, wire: wire, images: delivered})
			continue
		}
		if err := emit(&msg, wire, nil); err != nil {
			return nil, "", nil, err
		}
	}
	if err := flush(); err != nil {
		return nil, "", nil, err
	}
	return messages, strings.Join(systems, "\n\n"), history, nil
}

func projectImage(ctx context.Context, access MediaAccess, role conversation.Role, plan media.Occurrence, cache map[string]imageEncoding, anthropic bool) (object, bool) {
	id := plan.Ref.ID
	if plan.DropReason != "" {
		var path string
		if plan.DropReason == media.NoVision && role == conversation.RoleUser && access.Path != nil {
			if found, err := access.Path(ctx, id); err == nil {
				path = found
			}
		}
		return textPart(media.Placeholder(plan.DropReason, role, path)), false
	}
	encoded, found := cache[id]
	if !found {
		if access.Read != nil {
			if data, err := access.Read(ctx, id); err == nil && data != nil {
				encoded = imageEncoding{data: base64.StdEncoding.EncodeToString(data), ok: true}
			}
		}
		cache[id] = encoded
	}
	if !encoded.ok {
		return textPart(unavailable), false
	}
	if anthropic {
		return object{"type": "image", "source": object{"type": "base64", "media_type": plan.Ref.MIME, "data": encoded.data}}, true
	}
	return object{"type": "image_url", "image_url": object{"url": "data:" + plan.Ref.MIME + ";base64," + encoded.data}}, true
}

func appendText(text string, tail []object) []object {
	if text == "" {
		return tail
	}
	return append([]object{textPart(text)}, tail...)
}

func (m *Min) openAIMessage(msg conversation.Message, extra []object) (object, error) {
	wire := object{"role": msg.Role}
	text := value(msg.Content)
	if msg.Role == conversation.RoleUser {
		text = msg.UserTextWithOrigin()
	}
	// Chat Completions has no tool error bit. An image can depict a partial result;
	// identify failures on the source tool message without changing text-only replies.
	if msg.FailedToolWithMedia() {
		text = "[tool error] " + text
	}
	if msg.Role == conversation.RoleAssistant {
		var body, thought strings.Builder
		var tools []object
		for _, block := range msg.Blocks {
			switch block.Type {
			case conversation.BlockText:
				body.WriteString(block.Text)
			case conversation.BlockThinking:
				if m.chatAPI != openAIChat && !block.Redacted {
					thought.WriteString(block.Thinking)
				}
			case conversation.BlockToolUse:
				arguments, err := wirejson.Prompt(toolInput(block))
				if err != nil {
					return nil, err
				}
				tools = append(tools, object{"type": "function", "id": block.ID, "function": object{"name": block.Name, "arguments": arguments}})
			}
		}
		text = body.String()
		if thought.Len() != 0 {
			wire["reasoning_content"] = thought.String()
		}
		if len(tools) > 0 {
			wire["tool_calls"] = tools
		}
	}
	wire["content"] = text
	if len(extra) > 0 {
		wire["content"] = appendText(text, extra)
	}
	if msg.ToolCallID != "" {
		wire["tool_call_id"] = msg.ToolCallID
	}
	return wire, nil
}

func anthropicMessage(msg conversation.Message, extra []object) (object, error) {
	var blocks []object
	role := msg.Role
	switch role {
	case conversation.RoleAssistant:
		for _, block := range msg.Blocks {
			switch block.Type {
			case conversation.BlockText:
				if block.Text != "" {
					blocks = append(blocks, textPart(block.Text))
				}
			case conversation.BlockThinking:
				if block.Redacted {
					blocks = append(blocks, object{"type": "redacted_thinking", "data": value(block.Signature)})
				} else if !zeroInfo(block) {
					blocks = append(blocks, object{"type": "thinking", "thinking": block.Thinking, "signature": value(block.Signature)})
				}
			case conversation.BlockToolUse:
				input, err := wirejson.Object(toolInput(block))
				if err != nil {
					return nil, err
				}
				blocks = append(blocks, object{"type": "tool_use", "id": block.ID, "name": block.Name, "input": input})
			}
		}
	case conversation.RoleTool:
		role = conversation.RoleUser
		var content any = value(msg.Content)
		if len(extra) > 0 {
			content = appendText(value(msg.Content), extra)
		}
		result := object{"type": "tool_result", "tool_use_id": msg.ToolCallID, "content": content}
		if msg.ToolSuccess != nil && !*msg.ToolSuccess {
			result["is_error"] = true
		}
		blocks = []object{result}
	case conversation.RoleUser:
		blocks = appendText(msg.UserTextWithOrigin(), extra)
	}
	if len(blocks) == 0 {
		return nil, nil
	}
	return object{"role": role, "content": blocks}, nil
}

func toolInput(block conversation.Block) json.RawMessage {
	if len(block.Input) == 0 {
		return json.RawMessage(`{}`)
	}
	return block.Input
}

func markLastCacheControl(messages []object) {
	if len(messages) == 0 {
		return
	}
	last := messages[len(messages)-1]
	if text, ok := last["content"].(string); ok {
		last["content"] = []object{textPart(text)}
	}
	blocks, _ := last["content"].([]object)
	for i := len(blocks) - 1; i >= 0; i-- {
		part := blocks[i]
		if part["type"] == "image" || part["type"] == "image_url" {
			continue
		}
		marked := maps.Clone(part)
		marked["cache_control"] = cacheControl()
		blocks[i] = marked
		return
	}
}
