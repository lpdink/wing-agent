package httpapi

import (
	"encoding/json"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

func wsWireScopedTools(t *testing.T, number json.Number) [][]byte {
	t.Helper()
	posted := make(chan Message, 1)
	_, server := testServer(t, Options{Sessions: acceptedMessages{wireSessions{posted: posted}}})
	ws := dial(t, server.URL+"/ws?client_id=prompt-host", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	input := map[string]any{"type": "object", "properties": map[string]any{
		"items":  map[string]any{"type": "array", "items": map[string]string{"type": "integer"}},
		"cursor": map[string]any{"anyOf": []map[string]string{{"type": "string"}, {"type": "null"}}},
	}, "required": []string{"items"}}
	arguments := map[string]any{"items": []int{1, 2}, "cursor": nil}
	if number != "" {
		input["properties"].(map[string]any)["limit"] = map[string]any{"const": number}
		arguments["bounds"] = []json.Number{number}
	}
	spec := ScopedToolSpec{Name: "enqueue", Description: "Queue items", InputSchema: mustEncode(input)}
	prompt := mustEncode(map[string]any{"session_id": wsWireSession, "request_id": wsWireRequest,
		"content": "queue these", "scoped_tools": []ScopedToolSpec{spec}})
	if err := ws.WriteMessage(websocket.TextMessage, prompt); err != nil {
		t.Fatal(err)
	}
	var message Message
	select {
	case message = <-posted:
	case <-time.After(5 * time.Second):
		t.Fatal("prompt not accepted")
	}
	if len(message.ScopedTools) != 1 || string(message.ScopedTools[0].InputSchema) != string(spec.InputSchema) {
		t.Fatalf("changed scoped tools: %+v", message.ScopedTools)
	}
	call := ToolCallRequest{SessionID: message.SessionID, RequestID: message.RequestID, CallID: wsWireID(17),
		Name: message.ScopedTools[0].Name, Arguments: mustEncode(arguments)}
	if err := message.Client.SendToolCall(t.Context(), call); err != nil {
		t.Fatal(err)
	}
	message.Client.CancelToolCall(call.CallID)
	var request, cancel json.RawMessage
	readWS(t, ws, &request)
	readWS(t, ws, &cancel)
	return [][]byte{prompt, request, cancel}
}

func wsWireScopedNumbers(t *testing.T) [][]byte {
	var samples [][]byte
	for _, number := range []json.Number{"18446744073709551617", "0.123456789012345678901", "90.33333333333333"} {
		samples = append(samples, wsWireScopedTools(t, number)[:2]...)
	}
	return samples
}

func TestScopedFrameErrorsStayOnTheSendingSocket(t *testing.T) {
	posted := make(chan Message, 4)
	_, server := testServer(t, Options{Sessions: acceptedMessages{wireSessions{posted: posted}}})
	for _, suffix := range []string{"", "?client_id=owner"} {
		ws := dial(t, server.URL+"/ws"+suffix, nil)
		var hello ConnectResponse
		readWS(t, ws, &hello)
		bad := map[string]any{"session_id": wsWireSession, "request_id": wsWireRequest, "content": "hidden", "scoped_tools": []string{}}
		if suffix != "" {
			bad["scoped_tools"] = nil
		}
		if err := ws.WriteJSON(bad); err != nil {
			t.Fatal(err)
		}
		var rejection ErrorFrame
		readWS(t, ws, &rejection)
		if rejection.Status != 400 || rejection.RequestID != wsWireRequest || rejection.SessionID != wsWireSession || len(posted) != 0 {
			t.Fatalf("unexpected admission or uncorrelated error: %+v", rejection)
		}
	}
}
