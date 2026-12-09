// Package tools owns executable tool bindings and their model declarations.
package tools

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

const DefaultNamespace = "default"

// Invocation grants the handler the capabilities of one session tool call.
type Invocation struct {
	SessionID, CallID, CWD string
	Yolo                   bool
	SetYolo                func(bool)
	SafeCommandPatterns    []string
	Ask                    AskPort
	MeasureBash            func(time.Duration) func()
	EmitDiff               func(Diff)
	Media                  MediaWriter
	Model                  string
	Vision                 bool
	ImageMaxBytes          int64
	ModelProviders         []ModelProvider
}

type AskPort interface {
	Ask(ctx context.Context, callID string, questions []Question, timeout time.Duration) (string, error)
}

type Question struct {
	ID          string   `json:"id"`
	Header      string   `json:"header"`
	Question    string   `json:"question"`
	MultiSelect bool     `json:"multiSelect"`
	Options     []Option `json:"options"`
}

type Option struct {
	Label       string `json:"label"`
	Description string `json:"description"`
}

type MediaWriter interface {
	WriteMedia(ctx context.Context, id string, data []byte) error
}

// ModelProvider gives ReadImage the config providers that declare the active
// model, in config order. VisionSibling is the first alternative, if any.
type ModelProvider struct {
	Name, VisionSibling string
}

type Diff struct {
	SessionID    string  `json:"session_id"`
	CallID       string  `json:"tool_call_id"`
	Path         string  `json:"path"`
	OldText      *string `json:"old_text,omitempty"`
	NewText      string  `json:"new_text"`
	OldStartLine int     `json:"old_start_line"`
	NewStartLine int     `json:"new_start_line"`
}

type Output struct {
	Content string
	Media   []conversation.MediaRef
}

type ToolError string

func (e ToolError) Error() string { return string(e) }

func fail(format string, args ...any) error { return ToolError(fmt.Sprintf(format, args...)) }

// Handler receives a JSON object. Its bytes and ordering are preserved for remote handlers.
type Handler func(context.Context, Invocation, json.RawMessage) (Output, error)

type Call struct {
	Name           string
	Arguments      json.RawMessage
	ArgumentsError string
}

type Result struct {
	Output
	Success    bool
	DurationMS *int64
}

// Execute returns a model-visible result or propagates cancellation to the turn
// owner, which commits the batch and synthesizes unfinished results.
func (s Snapshot) Execute(ctx context.Context, inv Invocation, call Call) (Result, error) {
	if err := ctx.Err(); err != nil {
		return Result{}, err
	}
	args := call.Arguments
	argsError := call.ArgumentsError
	if argsError == "" {
		if len(args) == 0 {
			args = json.RawMessage(`{}`)
		}
		trimmed := strings.TrimSpace(string(args))
		if !strings.HasPrefix(trimmed, "{") || !json.Valid(args) {
			argsError = "Tool arguments must be a valid JSON object."
		}
	}
	if argsError != "" {
		return Result{Output: Output{Content: fmt.Sprintf("Error: tool call '%s' was NOT executed — the arguments you generated are invalid.\n%s\nPlease re-issue the tool call with corrected arguments.", call.Name, argsError)}}, nil
	}
	binding, ok := s.byName[call.Name]
	if !ok {
		return Result{Output: Output{Content: fmt.Sprintf("Error: unknown tool: %s, or you don't have permission to use it.", call.Name)}}, nil
	}
	started := time.Now()
	out, err := binding.handler(ctx, inv, args)
	if err != nil && ctx.Err() != nil {
		return Result{}, ctx.Err()
	}
	duration := time.Since(started).Milliseconds()
	if err != nil {
		var toolErr ToolError
		if errors.As(err, &toolErr) {
			out = Output{Content: toolErr.Error()}
		} else {
			out = Output{Content: fmt.Sprintf("Error executing tool '%s': %v", call.Name, err)}
		}
	}
	return Result{Output: out, Success: err == nil, DurationMS: &duration}, nil
}

// decodeArgs applies JSON values over the defaults declared by a builtin.
// Unknown keys are ignored, as in the Python executor's signature filter.
func decodeArgs(raw json.RawMessage, into any, required ...string) error {
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil {
		return err
	}
	for _, key := range required {
		v, ok := fields[key]
		if !ok {
			return fmt.Errorf("missing required argument: '%s'", key)
		}
		if string(v) == "null" {
			return fmt.Errorf("invalid null argument: '%s'", key)
		}
	}
	return json.Unmarshal(raw, into)
}
