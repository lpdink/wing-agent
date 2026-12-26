package provider

import (
	"encoding/json"
	"maps"
	"math/big"
	"slices"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

type anthropicUsage struct {
	Input       *json.Number `json:"input_tokens"`
	Output      *json.Number `json:"output_tokens"`
	CacheRead   *json.Number `json:"cache_read_input_tokens"`
	CacheCreate *json.Number `json:"cache_creation_input_tokens"`
}

func (u *anthropicUsage) update(delta anthropicUsage) {
	if delta.Input != nil {
		u.Input = delta.Input
	}
	if delta.Output != nil {
		u.Output = delta.Output
	}
	if delta.CacheRead != nil {
		u.CacheRead = delta.CacheRead
	}
	if delta.CacheCreate != nil {
		u.CacheCreate = delta.CacheCreate
	}
}

func (u anthropicUsage) counts() (prompt, completion, cached json.Number) {
	var total, part big.Int
	for _, tokens := range []*json.Number{u.Input, u.CacheRead, u.CacheCreate} {
		if tokens != nil {
			if _, ok := part.SetString(tokens.String(), 10); ok {
				total.Add(&total, &part)
			}
		}
	}
	return json.Number(total.String()), value(u.Output), value(u.CacheRead)
}

type anthropicBlockData struct {
	Type      string
	Text      string
	Thinking  string
	Signature *string
	Data      string
	ID        string
	Name      string
	Input     json.RawMessage
}

type anthropicBlock struct {
	block     conversation.Block
	text      strings.Builder
	thinking  strings.Builder
	signature strings.Builder
}

func (b *anthropicBlock) snapshot() conversation.Block {
	block := b.block
	switch block.Type {
	case conversation.BlockText:
		block.Text = b.text.String()
	case conversation.BlockThinking:
		if !block.Redacted {
			block.Thinking = b.thinking.String()
			signature := b.signature.String()
			block.Signature = &signature
		}
	}
	return block
}

func (s *attemptState) anthropicBlocks() []conversation.Block {
	blocks := make([]conversation.Block, 0, len(s.indexed))
	for _, index := range slices.Sorted(maps.Keys(s.indexed)) {
		if s.pending[index] != nil {
			continue
		}
		block := s.indexed[index].snapshot()
		if !zeroInfo(block) {
			blocks = append(blocks, block)
		}
	}
	return blocks
}

func (s *attemptState) anthropicEvent(event string, data []byte) *Frame {
	switch event {
	case "content_block_start":
		var payload struct {
			Index int
			Block anthropicBlockData `json:"content_block"`
		}
		if json.Unmarshal(data, &payload) == nil {
			return s.anthropicStart(payload.Index, payload.Block)
		}
	case "content_block_delta":
		var payload struct {
			Index int
			Delta anthropicDelta
		}
		if json.Unmarshal(data, &payload) == nil {
			return s.anthropicDelta(payload.Index, payload.Delta)
		}
	case "content_block_stop":
		var payload struct{ Index int }
		if json.Unmarshal(data, &payload) == nil {
			return s.anthropicStop(payload.Index)
		}
	case "message_start":
		var payload struct {
			Message struct{ Usage anthropicUsage }
		}
		if json.Unmarshal(data, &payload) == nil {
			usage := payload.Message.Usage
			usage.Output = nil
			s.anthroUsage.update(usage)
		}
	case "message_delta":
		var payload struct {
			Usage anthropicUsage
			Delta struct {
				StopReason *string `json:"stop_reason"`
			}
		}
		if json.Unmarshal(data, &payload) == nil {
			s.anthroUsage.update(payload.Usage)
			if value(payload.Delta.StopReason) != "" {
				s.stopReason = payload.Delta.StopReason
			}
		}
	case "message_stop":
		s.final = s.anthropicBlocks()
		return &Frame{Blocks: s.final, Usage: s.streamUsage(s.anthroUsage.counts()), ToolAttempted: s.toolAttempted}
	}
	return nil
}

func (s *attemptState) anthropicStart(index int, raw anthropicBlockData) *Frame {
	block := &anthropicBlock{}
	switch raw.Type {
	case "text":
		block.block.Type = conversation.BlockText
	case "thinking":
		block.block.Type = conversation.BlockThinking
	case "redacted_thinking":
		block.block = conversation.Block{Type: conversation.BlockThinking, Redacted: true, Signature: &raw.Data}
		s.tick()
	case "server_tool_use":
		s.toolAttempted = true
		return nil
	case "tool_use":
		s.toolAttempted = true
		if raw.ID == "" {
			return &Frame{ToolAttempted: true, droppedTool: &raw.Name}
		}
		block.block = finalizedTool(raw.ID, raw.Name, "")
		s.pending[index] = &pendingCall{id: raw.ID, name: raw.Name}
		s.tick()
	default:
		return nil
	}
	s.indexed[index] = block
	if raw.Type == "tool_use" || raw.Type == "redacted_thinking" {
		return &Frame{ToolAttempted: raw.Type == "tool_use"}
	}
	return nil
}

type anthropicDelta struct {
	Type        string
	Text        string
	Thinking    string
	Signature   string
	PartialJSON argumentText `json:"partial_json"`
}

func (s *attemptState) anthropicDelta(index int, delta anthropicDelta) *Frame {
	block := s.indexed[index]
	frame := &Frame{}
	switch delta.Type {
	case "text_delta":
		if delta.Text != "" {
			s.tick()
		}
		if block != nil && block.block.Type == conversation.BlockText {
			block.text.WriteString(delta.Text)
		}
		frame.Text = delta.Text
	case "thinking_delta":
		if delta.Thinking != "" {
			s.tick()
		}
		if block != nil && block.block.Type == conversation.BlockThinking && !block.block.Redacted {
			block.thinking.WriteString(delta.Thinking)
		}
		frame.Thinking = delta.Thinking
	case "signature_delta":
		if delta.Signature != "" && block != nil && block.block.Type == conversation.BlockThinking && !block.block.Redacted {
			block.signature.WriteString(delta.Signature)
			return frame
		}
		return nil
	case "input_json_delta":
		s.toolAttempted = true
		call := s.pending[index]
		if call == nil {
			return nil
		}
		call.appendArgs(delta.PartialJSON)
		if call.id == "" || call.emitted == call.args.Len() {
			return nil
		}
		frame.ToolDeltas = []ToolDelta{call.delta(false)}
	default:
		return nil
	}
	frame.Usage = s.streamUsage("", "", "")
	return frame
}

func (s *attemptState) anthropicStop(index int) *Frame {
	call := s.pending[index]
	delete(s.pending, index)
	if call == nil || call.id == "" {
		return nil
	}
	tool := call.finalize()
	if block := s.indexed[index]; block != nil && block.block.Type == conversation.BlockToolUse {
		block.block = tool
	}
	return &Frame{ToolCalls: []conversation.Block{tool}, ToolDeltas: []ToolDelta{call.delta(true)}, Usage: s.streamUsage("", "", "")}
}

func (s *attemptState) anthropicResponse(data []byte, elapsed time.Duration) (Frame, error) {
	var response struct {
		Content    []anthropicBlockData
		Usage      anthropicUsage
		StopReason *string `json:"stop_reason"`
	}
	if err := json.Unmarshal(data, &response); err != nil {
		return Frame{}, err
	}
	var text, thinking strings.Builder
	var tools []conversation.Block
	s.final = make([]conversation.Block, 0, len(response.Content))
	for _, raw := range response.Content {
		var block conversation.Block
		switch raw.Type {
		case "text":
			text.WriteString(raw.Text)
			block = conversation.Block{Type: conversation.BlockText, Text: raw.Text}
		case "thinking":
			thinking.WriteString(raw.Thinking)
			block = conversation.Block{Type: conversation.BlockThinking, Thinking: raw.Thinking, Signature: raw.Signature}
		case "redacted_thinking":
			block = conversation.Block{Type: conversation.BlockThinking, Redacted: true, Signature: &raw.Data}
		case "tool_use":
			s.toolAttempted = true
			input := string(raw.Input)
			if input == "null" {
				input = ""
			}
			block = finalizedTool(raw.ID, raw.Name, input)
			tools = append(tools, block)
		case "server_tool_use":
			s.toolAttempted = true
			continue
		default:
			continue
		}
		if !zeroInfo(block) {
			s.final = append(s.final, block)
		}
	}
	s.stopReason = response.StopReason
	prompt, completion, cached := response.Usage.counts()
	usage := s.makeUsage(prompt, completion, cached, elapsed, elapsed)
	return s.publish(Frame{
		Text: text.String(), Thinking: thinking.String(), ToolCalls: tools, Blocks: s.final, Usage: usage,
		ToolAttempted: s.toolAttempted, emptyPayload: len(response.Content) == 0,
	}), nil
}
