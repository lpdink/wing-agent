// Package provider adapts conversation messages to upstream model calls.
package provider

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

// Protocol selects the upstream API.
type Protocol string

const (
	OpenAI    Protocol = "openai"
	Anthropic Protocol = "anthropic"
)

// Config describes one provider connection and its request defaults.
type Config struct {
	Protocol Protocol
	BaseURL  string
	APIKey   string
}

// Call describes a model invocation.
type Call struct {
	Model    string
	Messages []conversation.Message
	Stream   bool
}

// Frame carries an incremental text fragment or an authoritative final array.
type Frame struct {
	Text   string
	Blocks []conversation.Block
}

// Result is the accumulated output, including on interruption.
type Result struct {
	Blocks []conversation.Block
	Final  bool
}

// Min executes isolated calls against one upstream configuration.
type Min struct {
	config Config
	client *http.Client
}

func New(config Config) (*Min, error) {
	if config.Protocol != OpenAI && config.Protocol != Anthropic {
		return nil, fmt.Errorf("unknown provider protocol %q", config.Protocol)
	}
	return &Min{config: config, client: &http.Client{}}, nil
}

func (m *Min) Generate(ctx context.Context, call Call, emit func(Frame)) (Result, error) {
	var result Result
	anthropic := m.config.Protocol == Anthropic
	messages := make([]map[string]any, 0, len(call.Messages))
	for _, msg := range call.Messages {
		text := ""
		if msg.Content != nil {
			text = *msg.Content
		}
		messages = append(messages, map[string]any{"role": msg.Role, "content": text})
	}
	body := map[string]any{"model": call.Model, "messages": messages, "stream": call.Stream}
	path := "/chat/completions"
	if anthropic {
		path = "/v1/messages"
		body["max_tokens"] = 128000
	}
	encoded, err := json.Marshal(body)
	if err != nil {
		return result, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, strings.TrimRight(m.config.BaseURL, "/")+path, bytes.NewReader(encoded))
	if err != nil {
		return result, err
	}
	req.Header.Set("Content-Type", "application/json")
	if anthropic {
		req.Header.Set("x-api-key", m.config.APIKey)
		req.Header.Set("anthropic-version", "2023-06-01")
	} else {
		req.Header.Set("Authorization", "Bearer "+m.config.APIKey)
	}
	resp, err := m.client.Do(req)
	if err != nil {
		return result, err
	}
	defer resp.Body.Close()
	if resp.StatusCode >= 400 {
		return result, fmt.Errorf("LLM API error %d", resp.StatusCode)
	}
	var text strings.Builder
	scan := bufio.NewScanner(resp.Body)
	for scan.Scan() {
		data, ok := strings.CutPrefix(scan.Text(), "data: ")
		if !ok {
			continue
		}
		if data == "[DONE]" {
			break
		}
		var event struct {
			Type    string
			Delta   struct{ Text string }
			Choices []struct{ Delta struct{ Content string } }
		}
		if json.Unmarshal([]byte(data), &event) != nil {
			continue
		}
		if event.Type == "message_stop" {
			result.Final = true
			break
		}
		fragment := event.Delta.Text
		if !anthropic && len(event.Choices) > 0 {
			fragment = event.Choices[0].Delta.Content
		}
		if fragment != "" {
			text.WriteString(fragment)
			if emit != nil {
				emit(Frame{Text: fragment})
			}
		}
	}
	result.Blocks = []conversation.Block{}
	if text.Len() > 0 {
		result.Blocks = append(result.Blocks, conversation.Block{Type: conversation.BlockText, Text: text.String()})
	}
	if err := scan.Err(); err != nil {
		return result, err
	}
	result.Final = result.Final || !anthropic
	if result.Final && emit != nil {
		emit(Frame{Blocks: result.Blocks})
	}
	return result, nil
}
