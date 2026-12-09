package provider

import (
	"encoding/json"
	"fmt"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

type openAIUsage struct {
	Prompt     int64 `json:"prompt_tokens"`
	Completion int64 `json:"completion_tokens"`
	Details    struct {
		Cached int64 `json:"cached_tokens"`
	} `json:"prompt_tokens_details"`
}

type openAITool struct {
	Index    int
	ID       string
	Function struct {
		Name      string
		Arguments string
	}
}

type openAIMessageData struct {
	Content   string
	Reasoning string       `json:"reasoning_content"`
	Tools     []openAITool `json:"tool_calls"`
}

type openAIResponseData struct {
	Choices []json.RawMessage
	Usage   openAIUsage
}

func openAIBlocks(thinking, text string, tools []conversation.Block) []conversation.Block {
	blocks := make([]conversation.Block, 0, 2+len(tools))
	if thinking != "" {
		blocks = append(blocks, conversation.Block{Type: conversation.BlockThinking, Thinking: thinking})
	}
	if text != "" {
		blocks = append(blocks, conversation.Block{Type: conversation.BlockText, Text: text})
	}
	return append(blocks, tools...)
}

func (s *attemptState) openAIEvent(data []byte) *Frame {
	var chunk openAIResponseData
	if json.Unmarshal(data, &chunk) != nil {
		return nil
	}
	frame := Frame{}
	if len(chunk.Choices) > 0 {
		var choice struct {
			Delta        openAIMessageData
			FinishReason *string `json:"finish_reason"`
		}
		if json.Unmarshal(chunk.Choices[0], &choice) != nil {
			return nil
		}
		delta := choice.Delta
		frame.Text, frame.Thinking = delta.Content, delta.Reasoning
		s.text.WriteString(delta.Content)
		s.thinking.WriteString(delta.Reasoning)
		if delta.Content != "" || delta.Reasoning != "" || len(delta.Tools) > 0 {
			s.tick()
		}
		if s.stopReason == nil && value(choice.FinishReason) != "" {
			s.stopReason = choice.FinishReason
		}
		isFinal := value(choice.FinishReason) == "tool_calls"
		s.openAIToolDeltas(delta.Tools, isFinal, &frame)
		if frame.Text == "" && frame.Thinking == "" && len(delta.Tools) == 0 && choice.FinishReason == nil && chunk.Usage == (openAIUsage{}) {
			return nil
		}
	}
	frame.Usage = s.streamUsage(chunk.Usage.Prompt, chunk.Usage.Completion, chunk.Usage.Details.Cached)
	return &frame
}

func (s *attemptState) openAIToolDeltas(deltas []openAITool, isFinal bool, frame *Frame) {
	if len(deltas) == 0 && !isFinal {
		return
	}
	for _, delta := range deltas {
		call := s.pending[delta.Index]
		if call == nil {
			call = &pendingCall{}
			s.pending[delta.Index] = call
			s.toolOrder = append(s.toolOrder, delta.Index)
		}
		if delta.ID != "" {
			call.id = delta.ID
		}
		if delta.Function.Name != "" {
			call.name = delta.Function.Name
		}
		call.args.WriteString(delta.Function.Arguments)
	}
	for _, index := range s.toolOrder {
		call := s.pending[index]
		if len(deltas) > 0 && call.id != "" && call.emitted < call.args.Len() {
			frame.ToolDeltas = append(frame.ToolDeltas, call.delta(isFinal))
		}
		if isFinal {
			frame.ToolCalls = append(frame.ToolCalls, finalizedTool(call.id, call.name, call.args.String()))
		}
	}
	if isFinal {
		s.tools = append(s.tools, frame.ToolCalls...)
		clear(s.pending)
		s.toolOrder = s.toolOrder[:0]
	}
}

func (s *attemptState) openAIResponse(data []byte, elapsed time.Duration) (Frame, error) {
	var response openAIResponseData
	if err := json.Unmarshal(data, &response); err != nil {
		return Frame{}, err
	}
	if len(response.Choices) == 0 {
		return Frame{}, fmt.Errorf("OpenAI response does not contain a choice")
	}
	var choice struct {
		Message      *openAIMessageData
		FinishReason *string `json:"finish_reason"`
	}
	if err := json.Unmarshal(response.Choices[0], &choice); err != nil {
		return Frame{}, err
	}
	msg := choice.Message
	if msg == nil {
		return Frame{}, fmt.Errorf("OpenAI response choice does not contain a message")
	}
	s.stopReason = choice.FinishReason
	var tools []conversation.Block
	for _, tool := range msg.Tools {
		tools = append(tools, finalizedTool(tool.ID, tool.Function.Name, tool.Function.Arguments))
	}
	s.final = openAIBlocks(msg.Reasoning, msg.Content, tools)
	u := response.Usage
	usage := s.makeUsage(u.Prompt, u.Completion, u.Details.Cached, elapsed, decodeRate(u.Completion, elapsed))
	return s.publish(Frame{Text: msg.Content, Thinking: msg.Reasoning, ToolCalls: tools, Blocks: s.final, Usage: usage}), nil
}
