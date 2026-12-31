// Package tools owns executable tool bindings and their model declarations.
package tools

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"reflect"
	"slices"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

const DefaultNamespace = "default"

// Invocation grants the handler the capabilities of one session tool call.
type Invocation struct {
	SessionID, CallID, CWD string
	TempDir                string
	Yolo                   bool
	SetYolo                func(bool)
	Ask                    AskPort
	MeasureBash            func(time.Duration) func()
	BashCapture            *BashCaptureLimits
	EmitDiff               func(Diff)
	EmitMemoryNotice       func(string)
	SetInterruptionHint    func(string)
	OnToolError            func(kind string)
	Media                  MediaWriter
	Images                 ImageCodec
	Model                  string
	Vision                 bool
	ImageMaxBytes          int64
	ImageMaxEdge           int64
	ModelProviders         []ModelProvider
}

// AskPort is bound to the invocation's session. Register the waiter before
// publishing the question, and settle it before returning. A call may ask again
// with the same ID. Return context.DeadlineExceeded when the waiter expires.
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

// ImageCodec is the media package's pure image inspection and display port.
// Inspect returns the MIME for a recognized signature even on a malformed header.
// For a valid header it also supplies dimensions and the content hash.
type ImageCodec struct {
	Inspect    func(data []byte) ImageHeader
	FormatSize func(bytes int64) string
	Envelope   func(path string, ref conversation.MediaRef, mtime int64) string
}

type ImageHeader struct {
	MIME, ID      string
	Width, Height int64
	AppleCgBI     bool
}

// ModelProvider gives Read the config providers that declare the active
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
	Content  string
	Media    []conversation.MediaRef
	budgeted bool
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

func (inv *Invocation) recordError(kind string) {
	if inv.OnToolError != nil {
		inv.OnToolError(kind)
	}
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
		inv.recordError("invalid_args")
		return Result{Output: Output{Content: fmt.Sprintf("Error: tool call '%s' was NOT executed — the arguments you generated are invalid.\n%s\nPlease re-issue the tool call with corrected arguments.", call.Name, argsError)}}, nil
	}
	binding, ok := s.byName[call.Name]
	if !ok {
		inv.recordError("unknown_tool")
		return Result{Output: Output{Content: fmt.Sprintf("Error: unknown tool: %s, or you don't have permission to use it.", call.Name)}}, nil
	}
	if binding.strictArgs != nil {
		var fields map[string]json.RawMessage
		if err := json.Unmarshal(args, &fields); err != nil {
			return Result{}, err
		}
		var unknown string
		found := false
		for name := range fields {
			if !slices.Contains(binding.strictArgs, name) && (!found || name < unknown) {
				unknown, found = name, true
			}
		}
		if found {
			inv.recordError("error")
			text := fmt.Sprintf("Unknown argument %s for %s. Use only %s.", displayRepr(unknown), call.Name, strings.Join(binding.strictArgs, ", "))
			return Result{Output: Output{Content: text}}, nil
		}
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
			inv.recordError("error")
			// An explicit tool failure can still include diagnostic images.
			out.Content = toolErr.Error()
		} else {
			inv.recordError("exception")
			out = Output{Content: fmt.Sprintf("Error executing tool '%s': %v", call.Name, err)}
		}
	}
	return Result{Output: out, Success: err == nil, DurationMS: &duration}, nil
}

// decodeArgs applies JSON values over the defaults declared by a builtin.
// Only exact field names bind. Keep numbers in untyped tool inputs intact.
func decodeArgs(raw json.RawMessage, into any, required ...string) error {
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil {
		return err
	}
	for _, key := range required {
		if _, ok := fields[key]; !ok {
			return fmt.Errorf("missing required argument: '%s'", key)
		}
	}
	dst := reflect.ValueOf(into).Elem()
	for i := range dst.NumField() {
		key := dst.Type().Field(i).Tag.Get("json")
		value, ok := fields[key]
		if !ok {
			continue
		}
		if string(value) == "null" && dst.Field(i).Type() != reflect.TypeFor[json.RawMessage]() {
			return fmt.Errorf("invalid null argument: '%s'", key)
		}
		decoder := json.NewDecoder(bytes.NewReader(value))
		decoder.UseNumber()
		if err := decoder.Decode(dst.Field(i).Addr().Interface()); err != nil {
			return fmt.Errorf("argument '%s': %w", key, err)
		}
	}
	return nil
}
