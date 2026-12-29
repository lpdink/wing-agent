package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	"image"
	"image/png"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

// Exercise both RPC directions on a real host socket, then capture the event and
// history projections of the same diagnostic image. Keep the RPC ID distinct.
func wsWireRemoteMedia(t *testing.T) [][]byte {
	t.Helper()
	port := testRemote{attached: make(chan *Client, 1), detached: make(chan *Client, 1), resolved: make(chan ToolCallResult, 1)}
	_, server := testServer(t, Options{RemoteTools: port})
	ws := dial(t, server.URL+"/ws?client_id=camera", nil)
	var connected ConnectResponse
	readWS(t, ws, &connected)
	client := <-port.attached
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	rpc := ToolCallRequest{CallID: wsWireID(89), Name: "Capture", Arguments: mustEncode(map[string]int{"screen": 2})}
	if err := client.SendToolCall(ctx, rpc); err != nil {
		t.Fatal(err)
	}
	var request json.RawMessage
	readWS(t, ws, &request)

	var data bytes.Buffer
	if err := png.Encode(&data, image.NewGray(image.Rect(0, 0, 3, 2))); err != nil {
		t.Fatal(err)
	}
	input := []struct {
		MIME string `json:"mime"`
		Data []byte `json:"data"`
	}{{"image/png", data.Bytes()}}
	frame := struct {
		Type string `json:"type"`
		ToolCallResult
	}{"tool_call_result", ToolCallResult{CallID: rpc.CallID, Result: "partial", IsError: true, Media: mustEncode(input)}}
	if err := ws.WriteMessage(websocket.TextMessage, mustEncode(frame)); err != nil {
		t.Fatal(err)
	}
	select {
	case got := <-port.resolved:
		if !bytes.Equal(mustEncode(got), mustEncode(frame.ToolCallResult)) {
			t.Fatalf("remote result changed: %+v", got)
		}
		frame.ToolCallResult = got
	case <-ctx.Done():
		t.Fatal("remote reply not delivered")
	}
	if err := json.Unmarshal(frame.Media, &input); err != nil {
		t.Fatal(err)
	}
	ref, err := media.UploadImageRef(input[0].Data, tools.DefaultImageMaxBytes, "")
	if err != nil {
		t.Fatal(err)
	}
	call := conversation.ToolCall{ID: wsWireCall, Name: rpc.Name, Arguments: rpc.Arguments}
	result := tools.Result{Success: !frame.IsError, Output: tools.Output{Content: frame.Result, Media: []conversation.MediaRef{ref}}}
	event := wsWireSessionEvent("tool_call_result", turn.ToolCallResultEvent(wsWireModel, call, result))
	event.UUID = wsWireID(90)
	if !client.Enqueue(wsWireProject(t, event)) {
		t.Fatal("result rejected")
	}
	var live json.RawMessage
	readWS(t, ws, &live)
	message := conversation.ProjectMessage(conversation.Message{UUID: wsWireID(91), Role: conversation.RoleTool,
		ToolCallID: call.ID, ToolSuccess: &result.Success, Content: &result.Content, Media: result.Media})
	return [][]byte{request, mustEncode(frame), live, mustEncode(message)}
}
