package app

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"reflect"
	"slices"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func coverageProvider(t *testing.T, protocol provider.Protocol, tools bool) (string, <-chan coverageFields) {
	t.Helper()
	requests := make(chan coverageFields, 24)
	var count atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		want := "/chat/completions"
		if protocol == provider.Anthropic {
			want = "/v1/messages"
		}
		if req.Method != http.MethodPost || req.URL.Path != want {
			t.Errorf("provider got %s %s, want POST %s", req.Method, req.URL.Path, want)
			w.WriteHeader(http.StatusNotFound)
			return
		}
		var body coverageFields
		if err := json.NewDecoder(req.Body).Decode(&body); err != nil {
			t.Error(err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		select {
		case requests <- body:
		default:
			t.Error("too many Provider requests")
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		if count.Add(1) == 1 && tools {
			coverageTwoTools(w, protocol)
			return
		}
		if protocol == provider.OpenAI {
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"reply"},"finish_reason":"stop"}]}`+"\n\ndata: [DONE]\n\n")
			return
		}
		fmt.Fprint(w, `data: {"type":"message_start","message":{"usage":{"input_tokens":10}}}`+"\n\n",
			`data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}`+"\n\n",
			`data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"reply"}}`+"\n\n",
			`data: {"type":"content_block_stop","index":0}`+"\n\n",
			`data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}`+"\n\n",
			`data: {"type":"message_stop"}`+"\n\n")
	}))
	t.Cleanup(server.Close)
	return server.URL, requests
}

func coverageReceive[T any](t *testing.T, source <-chan T) T {
	t.Helper()
	select {
	case value := <-source:
		return value
	case <-time.After(8 * time.Second):
		t.Fatal("timed out waiting for fixture signal")
		var zero T
		return zero
	}
}

func TestCoverageSteerKeepsRemoteResultsAndMediaOrderInBothProtocols(t *testing.T) {
	for _, protocol := range []provider.Protocol{provider.OpenAI, provider.Anthropic} {
		t.Run(string(protocol), func(t *testing.T) {
			upstream, requests := coverageProvider(t, protocol, true)
			h := startCoverageGateway(t, upstream, protocol, nil)
			toolhost := h.socket(t, "coverage-toolhost")
			tools := []coverageFields{{"name": "Echo", "params": []coverageFields{{"name": "label", "type": "string"}}}}
			h.json(t, http.MethodPost, "/api/tools/register", coverageFields{"tools": tools}, toolhost.id, http.StatusOK)
			id := h.create(t, "coverage-steer", coverageFields{"tools": []string{"coverage-toolhost.Echo"}})
			client := h.socket(t, "old-observer")
			h.subscribe(t, client, id)
			images := [][]byte{coveragePNG(t, 42), coveragePNG(t, 134)}
			refs := []coverageFields{h.upload(t, id, images[0]), h.upload(t, id, images[1])}
			client.send(t, coverageMessage(id, "start", "run tools"))
			client.expect(t, "user_message_committed", "error")
			coverageReceive(t, requests)
			callIDs := make(map[string]string)
			for range 2 {
				frame := toolhost.expect(t, "tool_call_request", "error")
				if frame["name"] != "Echo" {
					t.Fatalf("remote tool frame: %+v", frame)
				}
				callIDs[frame["arguments"].(map[string]any)["label"].(string)] = frame["call_id"].(string)
			}
			if callIDs["first"] == "" || callIDs["second"] == "" || callIDs["first"] == callIDs["second"] {
				t.Fatalf("remote calls have incorrect identities: %v", callIDs)
			}
			observer := h.socket(t, "joining-observer")
			h.subscribe(t, observer, id)
			for n, ref := range refs {
				msg := coverageMessage(id, fmt.Sprintf("extra-%d", n), "same")
				msg["media"] = []coverageFields{ref}
				client.send(t, msg)
				for _, ws := range []coverageSocket{client, observer} {
					queued := ws.expect(t, "user_message_queued", "user_message_committed", "error")
					if queued["origin_request_id"] != msg["request_id"] {
						t.Fatalf("queued request: %+v", queued)
					}
				}
			}
			for _, pair := range []struct{ label, id, output string }{{"second", "call-b", "remote output B"}, {"first", "call-a", "remote output A"}} {
				toolhost.send(t, coverageFields{"type": "tool_call_result", "call_id": callIDs[pair.label], "result": pair.output})
				for _, ws := range []coverageSocket{client, observer} {
					result := ws.expect(t, "tool_call_result", "user_message_committed", "error", "sync_session")
					if result["tool_call_id"] != pair.id || result["tool_name"] != "Echo" || result["tool_result"] != pair.output || result["tool_success"] != true {
						t.Fatalf("tool completion order: %+v", result)
					}
				}
				if pair.id == "call-b" && len(requests) != 0 {
					t.Fatal("partial tool batch reached Provider")
				}
			}
			commit := client.expect(t, "user_message_committed", "error")
			other := observer.expect(t, "user_message_committed", "error")
			if commit["message_uuid"] == "" || !reflect.DeepEqual(commit, other) || commit["content"] != "same\nsame" ||
				!reflect.DeepEqual(commit["origin_request_ids"], []any{"extra-0", "extra-1"}) {
				t.Fatalf("batch receipts differ: %+v, %+v", commit, other)
			}
			assertCoverageSteerRequest(t, protocol, coverageReceive(t, requests), images)
			for _, ws := range []coverageSocket{client, observer} {
				ws.expect(t, "done", "error", "sync_session")
			}
			reconnected := h.socket(t, "reconnected-observer")
			sync := h.subscribe(t, reconnected, id)
			assertCoverageSteerHistory(t, commit, sync, coverageRows(t, h.history(t, id)), refs)
		})
	}
}

func assertCoverageSteerRequest(t *testing.T, protocol provider.Protocol, body coverageFields, images [][]byte) {
	t.Helper()
	messages := body["messages"].([]any)
	var roles []string
	for _, m := range messages {
		roles = append(roles, m.(map[string]any)["role"].(string))
	}
	ids, results := []string{"call-a", "call-b"}, []string{"remote output A", "remote output B"}
	var blocks []any
	if protocol == provider.OpenAI {
		if !slices.Equal(roles, []string{"system", "user", "assistant", "tool", "tool", "user"}) {
			t.Fatalf("OpenAI roles: %v", roles)
		}
		calls := messages[2].(map[string]any)["tool_calls"].([]any)
		if len(calls) != len(ids) {
			t.Fatalf("OpenAI assistant calls: %v", calls)
		}
		for i, id := range ids {
			call, reply := calls[i].(map[string]any), messages[i+3].(map[string]any)
			if call["id"] != id || call["type"] != "function" || reply["tool_call_id"] != id || reply["content"] != results[i] {
				t.Fatalf("OpenAI tool pairing at %d: call=%v reply=%v", i, call, reply)
			}
		}
		var ok bool
		blocks, ok = messages[5].(map[string]any)["content"].([]any)
		if !ok {
			t.Fatalf("OpenAI steer content missing media blocks: %v", messages[5])
		}
	} else {
		if !slices.Equal(roles, []string{"user", "assistant", "user"}) {
			t.Fatalf("Anthropic roles: %v", roles)
		}
		calls := messages[1].(map[string]any)["content"].([]any)
		blocks = messages[2].(map[string]any)["content"].([]any)
		if len(calls) != len(ids) || len(blocks) != 5 {
			t.Fatalf("Anthropic tool blocks: calls=%v response=%v", calls, blocks)
		}
		for i, id := range ids {
			call, reply := calls[i].(map[string]any), blocks[i].(map[string]any)
			if call["type"] != "tool_use" || call["id"] != id || reply["type"] != "tool_result" || reply["tool_use_id"] != id || reply["content"] != results[i] {
				t.Fatalf("Anthropic tool pairing at %d: call=%v reply=%v", i, call, reply)
			}
		}
		blocks = blocks[2:]
	}
	if len(blocks) != 3 || !reflect.DeepEqual(blocks[0], coverageFields{"type": "text", "text": "same\nsame"}) {
		t.Fatalf("steer content blocks: %v", blocks)
	}
	for i, image := range images {
		block := blocks[i+1].(map[string]any)
		if protocol == provider.OpenAI {
			if block["type"] != "image_url" || block["image_url"].(map[string]any)["url"] != "data:image/png;base64,"+base64.StdEncoding.EncodeToString(image) {
				t.Fatalf("OpenAI image block %d: %v", i, block)
			}
			continue
		}
		source := block["source"].(map[string]any)
		decoded, err := base64.StdEncoding.DecodeString(source["data"].(string))
		if err != nil || block["type"] != "image" || source["type"] != "base64" || source["media_type"] != "image/png" || !bytes.Equal(decoded, image) {
			t.Fatalf("Anthropic image block %d: %v, %v", i, block, err)
		}
	}
}

func assertCoverageSteerHistory(t *testing.T, commit, sync coverageFields, rows []coverageFields, refs []coverageFields) {
	t.Helper()
	wantIDs := []any{refs[0]["id"], refs[1]["id"]}
	for _, source := range [][]any{sync["messages"].([]any), slices.Collect(func(yield func(any) bool) {
		for _, row := range rows {
			if !yield(row) {
				return
			}
		}
	})} {
		count := 0
		for _, item := range source {
			row := item.(map[string]any)
			if row["uuid"] != commit["message_uuid"] {
				continue
			}
			count++
			var ids []any
			for _, ref := range row["media"].([]any) {
				ids = append(ids, ref.(map[string]any)["id"])
			}
			if row["content"] != commit["content"] || row["role"] != "user" || !slices.Equal(ids, wantIDs) {
				t.Fatalf("committed message changed in history: %v", row)
			}
		}
		if count != 1 {
			t.Fatalf("steer UUID found %d times in history: %v", count, source)
		}
	}
	var tools []string
	for _, row := range rows {
		if row["role"] == "tool" {
			tools = append(tools, row["tool_call_id"].(string)+":"+row["content"].(string))
		}
	}
	if !slices.Equal(tools, []string{"call-a:remote output A", "call-b:remote output B"}) {
		t.Fatalf("persisted tool pairs: %v", tools)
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
