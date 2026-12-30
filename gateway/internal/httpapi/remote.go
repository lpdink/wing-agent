package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	jsonv2 "encoding/json/v2"
	"errors"
	"net/http"
	"strings"
)

// RemoteTools connects the transport to the application-owned tool registry
// and call manager. Attach and Detach are paired for each upgraded connection
// with a declared ID. The application uses the handle to check result ownership.
type RemoteTools interface {
	Attach(*Client)
	Detach(*Client)
	Register(context.Context, *Client, string, []RemoteToolSpec) ([]string, error)
	Resolve(*Client, ToolCallResult)
}

type RemoteToolSpec struct {
	Name        string          `json:"name"`
	LLMName     *string         `json:"llm_name"`
	Description string          `json:"description"`
	Params      []ToolParam     `json:"params"`
	InputSchema json.RawMessage `json:"input_schema,omitempty"`
}

type ToolParam struct {
	Name        string          `json:"name"`
	Type        string          `json:"type"`
	Description string          `json:"description"`
	Default     json.RawMessage `json:"default"`
	Required    *bool           `json:"required"`
	Enum        []string        `json:"enum"`
	Items       json.RawMessage `json:"items"`
}

type ToolCallRequest struct {
	CallID    string          `json:"call_id"`
	Name      string          `json:"name"`
	Arguments json.RawMessage `json:"arguments"`
}

type ToolCallResult struct {
	CallID  string          `json:"call_id"`
	Result  string          `json:"result"`
	IsError bool            `json:"is_error"`
	Media   json.RawMessage `json:"media,omitempty"`
}

// SendToolCall writes one unchunked RPC frame. A nil result confirms the write,
// within the shared dispatch and response deadline.
func (c *Client) SendToolCall(ctx context.Context, call ToolCallRequest) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if !c.declared {
		return errDisconnected
	}
	if call.Arguments == nil {
		call.Arguments = json.RawMessage(`{}`)
	}
	data, err := encodeJSON(struct {
		Type string `json:"type"`
		ToolCallRequest
	}{"tool_call_request", call})
	if err != nil {
		return err
	}
	if len(data) > HardFrameBytes {
		return errors.New("tool call exceeds WebSocket frame limit")
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	sent := make(chan struct{})
	if !c.enqueue(outbound{frames: [][]byte{data}, bytes: len(data), sent: sent, ctx: ctx}) {
		return errDisconnected
	}
	select {
	case <-sent:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	case <-c.ctx.Done():
		return errDisconnected
	}
}

// ToolCallCancel asks a still-running remote handler to stop. Cancellation is
// sent as an ordinary ordered frame on every declared host connection, including
// tool_runtime sockets that do not receive session events.
type ToolCallCancel struct {
	Type   string `json:"type"`
	CallID string `json:"call_id"`
}

// CancelToolCall queues behind the request even if its send budget expired.
func (c *Client) CancelToolCall(id string) {
	if !c.declared || c.ctx.Err() != nil {
		return
	}
	data := mustEncode(ToolCallCancel{Type: "tool_call_cancel", CallID: id})
	if len(data) > HardFrameBytes {
		return
	}
	c.enqueue(outbound{frames: [][]byte{data}, bytes: len(data), sent: make(chan struct{})})
}

func (s *Server) registerTools(w http.ResponseWriter, r *http.Request) {
	// Pin the connection before reading the body. A reconnect reusing the
	// client ID must not inherit an older, still uploading registration.
	id, idErr := RequireClientID(r)
	c := s.Client(id)
	body := struct {
		HostID *string           `json:"host_id"`
		Tools  []json.RawMessage `json:"tools"`
	}{HostID: new(id)}
	if err := DecodeJSON(w, r, &body); err != nil {
		WriteError(w, err)
		return
	}
	if body.Tools == nil {
		WriteError(w, required("tools"))
		return
	}
	specs := make([]RemoteToolSpec, 0, len(body.Tools))
	for _, raw := range body.Tools {
		spec, err := decodeRemoteTool(raw)
		if err != nil {
			WriteError(w, &Error{Status: 422, Detail: err.Error()})
			return
		}
		specs = append(specs, spec)
	}
	if idErr != nil {
		WriteError(w, idErr)
		return
	}
	if body.HostID == nil {
		WriteError(w, &Error{Status: 422, Detail: "host_id cannot be null. Omit host_id to use client_id."})
		return
	}
	hostID := *body.HostID
	if hostID == "" || hostID == "default" || hostID != strings.TrimSpace(hostID) || strings.Contains(hostID, ".") {
		WriteError(w, &Error{Status: 422, Detail: "host_id must be nonempty, without dots or surrounding whitespace, and cannot be 'default'"})
		return
	}
	if c == nil || !c.declared || !c.isReady() {
		WriteError(w, &Error{Status: 400, Detail: "client '" + id + "' has no active WebSocket connection"})
		return
	}
	refs, err := s.options.RemoteTools.Register(r.Context(), c, hostID, specs)
	if err != nil {
		var coded *Error
		if !errors.As(err, &coded) {
			err = &Error{Status: 400, Detail: err.Error()}
		}
		WriteError(w, err)
		return
	}
	if refs == nil {
		refs = []string{}
	}
	WriteJSON(w, 200, struct {
		OK
		Registered []string `json:"registered"`
	}{OK{true}, refs})
}

func decodeRemoteTool(raw json.RawMessage) (RemoteToolSpec, error) {
	description := ""
	body := struct {
		Name        *string         `json:"name"`
		LLMName     *string         `json:"llm_name"`
		Description *string         `json:"description"`
		Params      json.RawMessage `json:"params"`
		InputSchema json.RawMessage `json:"input_schema"`
	}{Description: &description}
	if err := json.Unmarshal(raw, &body); err != nil || body.Name == nil || body.Description == nil {
		return RemoteToolSpec{}, errors.New("invalid remote tool: name and non-null description required")
	}
	spec := RemoteToolSpec{Name: *body.Name, LLMName: body.LLMName, Description: *body.Description, Params: []ToolParam{}}
	if body.InputSchema != nil {
		spec.InputSchema = bytes.Clone(body.InputSchema)
	}
	if body.Params != nil {
		var params []json.RawMessage
		if err := json.Unmarshal(body.Params, &params); err != nil || params == nil {
			return RemoteToolSpec{}, errors.New("tool params must be a list")
		}
		for _, raw := range params {
			paramDescription := ""
			var param struct {
				Name        *string         `json:"name"`
				Type        string          `json:"type"`
				Description *string         `json:"description"`
				Default     json.RawMessage `json:"default"`
				Required    json.RawMessage `json:"required"`
				Enum        []string        `json:"enum"`
				Items       json.RawMessage `json:"items"`
			}
			param.Description = &paramDescription
			if err := json.Unmarshal(raw, &param); err != nil || param.Name == nil || param.Description == nil {
				return RemoteToolSpec{}, errors.New("invalid tool parameter: name and non-null description required")
			}
			var required *bool
			if len(param.Required) > 0 && !bytes.Equal(param.Required, []byte("null")) {
				value, detail := decodeModelBoolean(param.Required)
				if detail != "" {
					return RemoteToolSpec{}, errors.New(detail)
				}
				required = &value
			}
			spec.Params = append(spec.Params, ToolParam{Name: *param.Name, Type: param.Type, Description: *param.Description,
				Default: param.Default, Required: required, Enum: param.Enum, Items: param.Items})
		}
	}
	return spec, spec.validate()
}

func (spec *RemoteToolSpec) validate() error {
	switch {
	case strings.TrimSpace(spec.Name) == "":
		return errors.New("tool name must not be empty")
	case spec.Name != strings.TrimSpace(spec.Name):
		return errors.New("tool name must not have leading/trailing whitespace")
	case strings.Contains(spec.Name, "."):
		return errors.New("tool name must not contain '.'")
	case spec.LLMName != nil && !requestIDPattern.MatchString(*spec.LLMName):
		return errors.New("llm_name must match ^[a-zA-Z0-9_-]{1,64}$ (provider function-name grammar)")
	case spec.LLMName == nil && !requestIDPattern.MatchString(spec.Name):
		return errors.New("effective LLM-visible name (llm_name or name) must match ^[a-zA-Z0-9_-]{1,64}$ (provider function-name grammar)")
	}
	if len(spec.InputSchema) != 0 {
		var schema map[string]json.RawMessage
		var kind string
		if json.Unmarshal(spec.InputSchema, &schema) != nil || schema == nil || json.Unmarshal(schema["type"], &kind) != nil || kind != "object" {
			return errors.New("tool input_schema must declare type object")
		}
		if len(spec.Params) != 0 {
			return errors.New("tool must provide either params or input_schema")
		}
	}
	for _, param := range spec.Params {
		if !paramType(param.Type) {
			return errors.New("invalid tool parameter type")
		}
		items := bytes.TrimSpace(param.Items)
		if len(items) != 0 && !bytes.Equal(items, []byte("null")) && items[0] != '{' {
			var kind string
			if json.Unmarshal(items, &kind) != nil || !paramType(kind) {
				return errors.New("invalid tool parameter items")
			}
		}
	}
	return nil
}

func paramType(kind string) bool {
	switch kind {
	case "string", "integer", "number", "boolean", "array", "object":
		return true
	default:
		return false
	}
}

// The type is optional when call_id is present. Explicit results without an
// ID still need a result-specific rejection, even on a general client socket.
func isToolResult(fields map[string]json.RawMessage) bool {
	if fields["call_id"] != nil {
		return true
	}
	var kind string
	raw := fields["type"]
	return raw != nil && json.Unmarshal(raw, &kind) == nil && kind == "tool_call_result"
}

func (s *Server) receiveToolResult(c *Client, raw []byte, fields map[string]json.RawMessage) {
	for _, field := range []string{"call_id", "result"} {
		if fields[field] == nil {
			s.rejectMalformedFrame(c, errors.New("invalid tool call result: "+field+" required"))
			return
		}
	}
	for _, field := range []string{"type", "call_id", "result", "is_error", "media"} {
		if bytes.Equal(fields[field], []byte("null")) {
			s.rejectMalformedFrame(c, errors.New("invalid tool call result: "+field))
			return
		}
	}
	body := struct {
		Type string `json:"type"`
		ToolCallResult
	}{Type: "tool_call_result"}
	if err := jsonv2.Unmarshal(raw, &body, jsonv2.RejectUnknownMembers(true)); err != nil || body.Type != "tool_call_result" {
		s.rejectMalformedFrame(c, errors.New("invalid tool call result"))
		return
	}
	if c.declared && s.options.RemoteTools != nil {
		s.options.RemoteTools.Resolve(c, body.ToolCallResult)
	}
}
