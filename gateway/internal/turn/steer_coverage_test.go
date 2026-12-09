package turn

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"image"
	"image/color"
	"image/png"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

type coverageRemoteSender chan tools.RemoteRequest

func (requests coverageRemoteSender) SendToolCall(ctx context.Context, request tools.RemoteRequest) error {
	select {
	case requests <- request:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func TestCoverageSteerKeepsRemoteResultsAndMediaOrderInBothProtocols(t *testing.T) {
	for _, protocol := range []provider.Protocol{provider.OpenAI, provider.Anthropic} {
		t.Run(string(protocol), func(t *testing.T) {
			registry := tools.NewRegistry()
			remote := tools.NewRemote(registry, nil)
			calls := make(coverageRemoteSender, 2)
			host, err := remote.Attach("toolhost", calls)
			if err != nil {
				t.Fatal(err)
			}
			defer remote.Drop(host, "fixture finished")
			refs, err := remote.RegisterBatch(host, []tools.Spec{{Name: "Echo", Params: []tools.Param{{Name: "label", Type: "string"}}}})
			if err != nil {
				t.Fatal(err)
			}
			bindings, missing := registry.ResolveRefs(refs)
			snapshot, err := tools.Bind(bindings)
			if err != nil || len(missing) != 0 {
				t.Fatalf("bind remote tool: %v, %v", missing, err)
			}
			declaration, err := json.Marshal(fields{"type": "function", "function": snapshot.Declarations()[0]})
			if err != nil {
				t.Fatal(err)
			}

			requests := make(chan []json.RawMessage, 2)
			var count atomic.Int32
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
				var body struct{ Messages []json.RawMessage }
				if err := json.NewDecoder(req.Body).Decode(&body); err != nil {
					t.Error(err)
					w.WriteHeader(http.StatusBadRequest)
					return
				}
				call := count.Add(1)
				select {
				case requests <- body.Messages:
				default:
					t.Error("unexpected model request")
					w.WriteHeader(http.StatusBadRequest)
					return
				}
				w.Header().Set("Content-Type", "text/event-stream")
				if call == 1 {
					coverageTwoTools(w, protocol)
					return
				}
				fixtureSSE(w, protocol, false)
			}))
			defer upstream.Close()
			disabled := false
			pool, err := provider.NewPool([]provider.Config{{Name: "fixture", Protocol: protocol, BaseURL: upstream.URL, ExplicitCacheMode: &disabled}})
			if err != nil {
				t.Fatal(err)
			}
			defer pool.Close()
			assets := make(map[string][]byte)
			var images []conversation.MediaRef
			for _, shade := range []uint8{42, 134} {
				img := image.NewGray(image.Rect(0, 0, 1, 1))
				img.SetGray(0, 0, color.Gray{Y: shade})
				var buf bytes.Buffer
				if err := png.Encode(&buf, img); err != nil {
					t.Fatal(err)
				}
				id := media.ID(buf.Bytes())
				assets[id] = buf.Bytes()
				images = append(images, conversation.MediaRef{ID: id, MIME: "image/png", Bytes: int64(buf.Len()), Width: 1, Height: 1})
			}
			binding := Binding{Model: "fixture-model", Provider: "fixture", Steer: true, Tools: snapshot,
				Declarations: []conversation.ToolDeclaration{{Name: "Echo", Namespace: "toolhost", OpenAI: declaration}},
				Invocation:   tools.Invocation{Vision: true}, GenerationRetry: &RetryPolicy{},
				Media: provider.MediaAccess{Read: func(_ context.Context, id string) ([]byte, error) { return assets[id], nil }},
			}
			runner := New(Dependencies{Generate: pool.Generate, Resolve: func(context.Context, *session.Turn) (Binding, error) { return binding, nil }})
			ctx, s, events := localSession(t, runner.Run, nil)
			if err := s.Post(ctx, session.Input{RequestID: "start", Content: "run tools"}); err != nil {
				t.Fatal(err)
			}
			callIDs := make(map[string]string)
			for range 2 {
				select {
				case call := <-calls:
					var args struct{ Label string }
					if err := json.Unmarshal(call.Arguments, &args); err != nil || call.Name != "Echo" {
						t.Fatalf("remote call: %+v, %v", call, err)
					}
					callIDs[args.Label] = call.CallID
				case <-ctx.Done():
					t.Fatal(ctx.Err())
				}
			}
			if _, err := s.Snapshot(ctx); err != nil {
				t.Fatal(err)
			}
			awaitEvent(t, ctx, events, "user_message_committed")
			for n, ref := range images {
				if err := s.Post(ctx, session.Input{RequestID: fmt.Sprintf("extra-%d", n), Content: "same", Media: []conversation.MediaRef{ref}}); err != nil {
					t.Fatal(err)
				}
			}
			if !remote.Resolve(host, callIDs["second"], "remote output B", false) {
				t.Fatal("second remote call could not be settled")
			}
			last := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
			if last["tool_call_id"] != "call-b" || count.Load() != 1 {
				t.Fatalf("first settlement advanced the model: %+v, calls=%d", last, count.Load())
			}
			if !remote.Resolve(host, callIDs["first"], "remote output A", false) {
				t.Fatal("first remote call could not be settled")
			}
			commit := awaitEvent(t, ctx, events, "user_message_committed").Data.(session.InputCommit)
			if !slices.Equal(commit.RequestIDs, []string{"extra-0", "extra-1"}) || !slices.Equal(commit.Message.Media, images) || commit.Message.Text() != "same\nsame" {
				t.Fatalf("batched commit = %+v", commit)
			}
			if result := awaitEvent(t, ctx, events, "done").Data.(session.Result); result.Err != nil || result.Text != "done" || count.Load() != 2 {
				t.Fatalf("turn = %+v, requests=%d", result, count.Load())
			}
			<-requests
			followup, err := json.Marshal(<-requests)
			if err != nil {
				t.Fatal(err)
			}
			order := []string{"remote output A", "remote output B", `same\nsame`, base64.StdEncoding.EncodeToString(assets[images[0].ID]), base64.StdEncoding.EncodeToString(assets[images[1].ID])}
			rest := string(followup)
			for _, token := range order {
				_, tail, found := strings.Cut(rest, token)
				if !found {
					t.Fatalf("follow-up request has missing or reordered %q: %s", token, followup)
				}
				rest = tail
			}
			history, err := s.Snapshot(ctx)
			if err != nil || len(history.Messages) != 6 || history.Messages[2].ToolCallID != "call-a" || history.Messages[3].ToolCallID != "call-b" || history.Messages[4].UUID != commit.Message.UUID {
				t.Fatalf("committed history = %+v, %v", history.Messages, err)
			}
		})
	}
}

func coverageTwoTools(w http.ResponseWriter, protocol provider.Protocol) {
	if protocol == provider.OpenAI {
		fmt.Fprint(w, `data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-a","function":{"name":"Echo","arguments":"{\"label\":\"first\"}"}},{"index":1,"id":"call-b","function":{"name":"Echo","arguments":"{\"label\":\"second\"}"}}]},"finish_reason":"tool_calls"}]}`+"\n\ndata: [DONE]\n\n")
		return
	}
	fmt.Fprint(w, `data: {"type":"message_start","message":{"usage":{"input_tokens":10}}}`+"\n\n")
	for i, call := range []struct{ id, label string }{{"call-a", "first"}, {"call-b", "second"}} {
		fmt.Fprintf(w, `data: {"type":"content_block_start","index":%d,"content_block":{"type":"tool_use","id":%q,"name":"Echo","input":{}}}`+"\n\n", i, call.id)
		fmt.Fprintf(w, `data: {"type":"content_block_delta","index":%d,"delta":{"type":"input_json_delta","partial_json":%q}}`+"\n\n", i, `{"label":"`+call.label+`"}`)
		fmt.Fprintf(w, `data: {"type":"content_block_stop","index":%d}`+"\n\n", i)
	}
	fmt.Fprint(w, `data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}`+"\n\n"+`data: {"type":"message_stop"}`+"\n\n")
}
