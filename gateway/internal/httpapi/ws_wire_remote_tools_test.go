package httpapi

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
)

// Generate ordinary remote tool RPC frames through the real websocket sender
// and cancellation queue. The host uses tool_runtime so no session events can
// accidentally carry the frames.
func wsWireRemoteTools(t *testing.T, number json.Number) [][]byte {
	t.Helper()
	port := testRemote{
		attached: make(chan *Client, 1), detached: make(chan *Client, 1),
		resolved: make(chan ToolCallResult, 1),
	}
	_, server := testServer(t, Options{RemoteTools: port, Policy: func() Policy {
		return Policy{AuthEnabled: true, Keys: []APIKey{{"key", RoleToolRuntime}}}
	}})
	ws := dial(t, server.URL+"/ws?client_id=remote-host&api_key=key", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	client := <-port.attached
	arguments := map[string]any{"items": []int{1, 2}, "cursor": nil}
	if number != "" {
		arguments["bounds"] = []json.Number{number}
	}
	call := ToolCallRequest{CallID: wsWireID(17), Name: "enqueue", Arguments: mustEncode(arguments)}
	if err := client.SendToolCall(t.Context(), call); err != nil {
		t.Fatal(err)
	}
	client.CancelToolCall(call.CallID)
	var request, cancel json.RawMessage
	readWS(t, ws, &request)
	readWS(t, ws, &cancel)
	return [][]byte{request, cancel}
}

func wsWireRemoteNumbers(t *testing.T) [][]byte {
	var samples [][]byte
	for _, number := range []json.Number{"18446744073709551617", "0.123456789012345678901", "90.33333333333333"} {
		samples = append(samples, wsWireRemoteTools(t, number)[0])
	}
	return samples
}

func TestRemoteCancelFrameReachesToolRuntimeHost(t *testing.T) {
	port := testRemote{
		attached: make(chan *Client, 1), detached: make(chan *Client, 1),
		resolved: make(chan ToolCallResult, 1),
	}
	s, server := testServer(t, Options{RemoteTools: port, Policy: func() Policy {
		return Policy{AuthEnabled: true, Keys: []APIKey{{"key", RoleToolRuntime}}}
	}})
	ws := dial(t, server.URL+"/ws?client_id=remote-host&api_key=key", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	client := <-port.attached
	if client.ReceivesEvents() {
		t.Fatal("tool_runtime unexpectedly receives events")
	}
	client.CancelToolCall("call-1")
	var cancel ToolCallCancel
	readWS(t, ws, &cancel)
	if cancel.Type != "tool_call_cancel" || cancel.CallID != "call-1" {
		t.Fatalf("unexpected cancel frame: %+v", cancel)
	}
	if stats := s.WebSocketStats(); stats.EventsChunked != 0 || stats.BacklogBytes != 0 {
		t.Fatalf("cancel frame counted as event batch: %+v", stats)
	}
}

func TestRemoteCancelIgnoresUndeclaredClosedAndOversized(t *testing.T) {
	s := New(Options{})
	defer s.Close()
	undeclared := wsWireClient(t, s, "")
	undeclared.CancelToolCall("ignored")
	closed := wsWireClient(t, s, "closed")
	closed.declared = true
	ctx, cancel := context.WithCancel(t.Context())
	closed.ctx, closed.cancel = ctx, cancel
	cancel()
	closed.CancelToolCall("closed")
	oversized := wsWireClient(t, s, "oversized")
	oversized.declared = true
	oversized.CancelToolCall(strings.Repeat("x", HardFrameBytes))
	for _, client := range []*Client{undeclared, closed, oversized} {
		if len(client.out) != 0 {
			t.Fatalf("ignored cancel queued frames: %s out=%d", client.id, len(client.out))
		}
	}
}
