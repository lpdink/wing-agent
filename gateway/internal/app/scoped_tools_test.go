package app

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

type remoteProviderRequest struct {
	body coverageFields
	raw  string
}

// testRemoteProvider emits tool calls for the first, third, and fifth calls,
// and plain assistant replies otherwise. Every request body is kept verbatim so
// schema numeric fidelity can be checked without float decoding.
func testRemoteProvider(t *testing.T) (string, <-chan remoteProviderRequest) {
	t.Helper()
	requests := make(chan remoteProviderRequest, 20)
	var count atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		data, err := io.ReadAll(req.Body)
		if err != nil {
			t.Error(err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		var body coverageFields
		if err := json.Unmarshal(data, &body); err != nil {
			t.Error(err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		requests <- remoteProviderRequest{body: body, raw: string(data)}
		w.Header().Set("Content-Type", "text/event-stream")
		index := count.Add(1)
		switch index {
		case 1:
			remoteToolCallSSE(w, "call-b", "Echo", `{"label":"b"}`)
		case 3:
			remoteToolCallSSE(w, "call-c", "Echo", `{"label":"c"}`)
		case 5:
			remoteToolCallSSE(w, "call-d", "Echo", `{"label":"d"}`)
		default:
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"reply"},"finish_reason":"stop"}]}`+"\n\ndata: [DONE]\n\n")
		}
	}))
	t.Cleanup(server.Close)
	return server.URL, requests
}

func remoteToolCallSSE(w http.ResponseWriter, id, name, args string) {
	fmt.Fprintf(w, `data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":%q,"function":{"name":%q,"arguments":%q}}]},"finish_reason":"tool_calls"}]}`+"\n\ndata: [DONE]\n\n", id, name, args)
}

func remoteToolsInRequest(request remoteProviderRequest) []coverageFields {
	tools, _ := request.body["tools"].([]any)
	out := make([]coverageFields, 0, len(tools))
	for _, raw := range tools {
		item, _ := raw.(coverageFields)
		fn, _ := item["function"].(coverageFields)
		out = append(out, fn)
	}
	return out
}

func remoteToolNames(request remoteProviderRequest) []string {
	var names []string
	for _, fn := range remoteToolsInRequest(request) {
		if name, ok := fn["name"].(string); ok {
			names = append(names, name)
		}
	}
	return names
}

func remoteToolDeclaration(request remoteProviderRequest, name string) (coverageFields, bool) {
	for _, fn := range remoteToolsInRequest(request) {
		if fn["name"] == name {
			return fn, true
		}
	}
	return nil, false
}

func waitSocketKind(t *testing.T, ws coverageSocket, kinds ...string) []coverageFields {
	t.Helper()
	wanted := make(map[string]bool, len(kinds))
	for _, kind := range kinds {
		wanted[kind] = true
	}
	var seen []coverageFields
	for range 80 {
		frame := ws.read(t)
		seen = append(seen, frame)
		if kind, _ := frame["type"].(string); wanted[kind] {
			return seen
		}
	}
	t.Fatalf("timed out waiting for one of %v", kinds)
	return nil
}

func TestOrdinaryRemoteHostSharedAcrossSessions(t *testing.T) {
	upstream, requests := testRemoteProvider(t)
	h := startCoverageGateway(t, upstream, provider.OpenAI, nil)
	host := h.socket(t, "remote-host")
	const inputSchema = `{"type":"object","properties":{"label":{"type":"string"},"limit":{"const":9007199254740993},"ratio":{"const":90.33333333333333}},"required":["label"]}`
	registration := `{"tools":[{"name":"Echo","description":"remote-marker","input_schema":` + inputSchema + `}]}`
	reply := h.request(t, http.MethodPost, "/api/tools/register", []byte(registration), "application/json", host.id, http.StatusOK)
	if !strings.Contains(string(reply), `"registered":["remote-host.Echo"]`) {
		t.Fatalf("register response: %s", reply)
	}
	listed := h.json(t, http.MethodGet, "/api/tools", nil, "", http.StatusOK)
	var listedEntry coverageFields
	for _, raw := range listed["tools"].([]any) {
		entry := raw.(coverageFields)
		if entry["ref"] == "remote-host.Echo" {
			listedEntry = entry
		}
	}
	if listedEntry == nil || listedEntry["llm_name"] != "Echo" || listedEntry["description"] != "remote-marker" {
		t.Fatalf("catalog entry missing: %+v", listedEntry)
	}

	// B gains the host tool through the normal explicit update entry.
	b := h.create(t, "consumer-b", coverageFields{"tools": []string{"Read"}})
	if info := h.json(t, http.MethodGet, "/api/session/info?session_id="+b, nil, "", http.StatusOK); !reflect.DeepEqual(info["tool_refs"], []any{"Read"}) {
		t.Fatalf("initial tool_refs: %+v", info["tool_refs"])
	}
	h.json(t, http.MethodPost, "/api/session/update", coverageFields{
		"session_id": b, "tools": []string{"Read", "remote-host.Echo"},
	}, "", http.StatusOK)
	if info := h.json(t, http.MethodGet, "/api/session/info?session_id="+b, nil, "", http.StatusOK); !reflect.DeepEqual(info["tool_refs"], []any{"Read", "remote-host.Echo"}) {
		t.Fatalf("updated tool_refs: %+v", info["tool_refs"])
	}
	observer := h.socket(t, "observer-b")
	h.subscribe(t, observer, b)
	observer.send(t, coverageMessage(b, "req-b", "run b"))
	call := host.expect(t, "tool_call_request", "error")
	if call["name"] != "Echo" || !reflect.DeepEqual(call["arguments"], coverageFields{"label": "b"}) {
		t.Fatalf("B tool call: %+v", call)
	}
	if _, present := call["session_id"]; present {
		t.Fatalf("ordinary call retained session_id: %+v", call)
	}
	if _, present := call["request_id"]; present {
		t.Fatalf("ordinary call retained request_id: %+v", call)
	}
	firstRequest := coverageReceive(t, requests)
	decl, ok := remoteToolDeclaration(firstRequest, "Echo")
	if !ok || decl["description"] != "remote-marker" {
		t.Fatalf("B provider declaration: %+v", decl)
	}
	if !strings.Contains(firstRequest.raw, `"const":9007199254740993`) || !strings.Contains(firstRequest.raw, `"const":90.33333333333333`) {
		t.Fatalf("provider schema lost numeric precision: %s", firstRequest.raw)
	}
	host.send(t, coverageFields{"type": "tool_call_result", "call_id": call["call_id"], "result": "echo: b"})
	secondRequest := coverageReceive(t, requests)
	if !strings.Contains(secondRequest.raw, "echo: b") {
		t.Fatalf("tool result missing from provider request: %s", secondRequest.raw)
	}
	waitSocketKind(t, observer, "done")
	history := string(h.history(t, b))
	if strings.Contains(history, "remote-marker") || strings.Contains(history, "9007199254740993") {
		t.Fatalf("ephemeral declaration leaked into history: %s", history)
	}
	if !strings.Contains(history, "echo: b") || !strings.Contains(history, "remote-host.Echo") && !strings.Contains(history, `"name":"Echo"`) {
		t.Fatalf("tool call/result missing from history: %s", history)
	}

	// C can select the same host tool and B removing it does not affect C.
	c := h.create(t, "consumer-c", coverageFields{"tools": []string{"remote-host.Echo"}})
	observerC := h.socket(t, "observer-c")
	h.subscribe(t, observerC, c)
	observerC.send(t, coverageMessage(c, "req-c", "run c"))
	callC := host.expect(t, "tool_call_request", "error")
	if callC["call_id"] == call["call_id"] || !reflect.DeepEqual(callC["arguments"], coverageFields{"label": "c"}) {
		t.Fatalf("C tool call: %+v", callC)
	}
	thirdRequest := coverageReceive(t, requests)
	if names := remoteToolNames(thirdRequest); !reflect.DeepEqual(names, []string{"Echo"}) {
		t.Fatalf("C explicit tools: %v", names)
	}
	host.send(t, coverageFields{"type": "tool_call_result", "call_id": callC["call_id"], "result": "echo: c"})
	coverageReceive(t, requests)
	waitSocketKind(t, observerC, "done")

	h.json(t, http.MethodPost, "/api/session/update", coverageFields{
		"session_id": b, "tools": []string{"Read"},
	}, "", http.StatusOK)
	if info := h.json(t, http.MethodGet, "/api/session/info?session_id="+b, nil, "", http.StatusOK); !reflect.DeepEqual(info["tool_refs"], []any{"Read"}) {
		t.Fatalf("B retained removed tool: %+v", info["tool_refs"])
	}
	if info := h.json(t, http.MethodGet, "/api/session/info?session_id="+c, nil, "", http.StatusOK); !reflect.DeepEqual(info["tool_refs"], []any{"remote-host.Echo"}) {
		t.Fatalf("B removal affected C: %+v", info["tool_refs"])
	}
	// Host disconnect withdraws the catalog and aborts an in-flight call.
	observerC.send(t, coverageMessage(c, "req-d", "run d"))
	_ = host.expect(t, "tool_call_request", "error")
	coverageReceive(t, requests)
	if err := host.conn.Close(); err != nil {
		t.Fatal(err)
	}
	seen := waitSocketKind(t, observerC, "done")
	var resultFrame coverageFields
	for _, frame := range seen {
		if frame["type"] == "tool_call_result" {
			resultFrame = frame
		}
	}
	if resultFrame == nil || resultFrame["tool_call_id"] != "call-d" || resultFrame["tool_success"] != false ||
		!strings.Contains(fmt.Sprint(resultFrame["tool_result"]), "aborted") {
		t.Fatalf("aborted result: %+v", resultFrame)
	}
	deadline := time.Now().Add(5 * time.Second)
	for {
		entries := h.json(t, http.MethodGet, "/api/tools", nil, "", http.StatusOK)["tools"].([]any)
		found := false
		for _, raw := range entries {
			if raw.(coverageFields)["ref"] == "remote-host.Echo" {
				found = true
			}
		}
		if !found {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("disconnected host tool still in catalog")
		}
		time.Sleep(10 * time.Millisecond)
	}
	infoC := h.json(t, http.MethodGet, "/api/session/info?session_id="+c, nil, "", http.StatusOK)
	if !reflect.DeepEqual(infoC["tool_refs"], []any{"remote-host.Echo"}) || len(infoC["tools"].([]any)) != 0 {
		t.Fatalf("offline stable selection: tool_refs=%v tools=%v", infoC["tool_refs"], infoC["tools"])
	}
	// The in-flight failure, next user turn, and explicit removal all preserve
	// their respective provider prefixes. Only B receives a change reminder.
	follow := coverageReceive(t, requests)
	if !strings.Contains(follow.raw, "aborted") || !reflect.DeepEqual(follow.body["tools"], thirdRequest.body["tools"]) {
		t.Fatalf("aborted call: %s", follow.raw)
	}
	observerC.send(t, coverageMessage(c, "req-e", "after disconnect"))
	afterC := coverageReceive(t, requests)
	if !strings.Contains(afterC.raw, "after disconnect") || !reflect.DeepEqual(afterC.body["tools"], thirdRequest.body["tools"]) || !strings.Contains(afterC.raw, inputSchema) {
		t.Fatalf("C lost frozen declarations: %s", afterC.raw)
	}
	waitSocketKind(t, observerC, "done")
	observerB := h.socket(t, "observer-b2")
	h.subscribe(t, observerB, b)
	observerB.send(t, coverageMessage(b, "req-f", "after remove"))
	afterB := coverageReceive(t, requests)
	if !strings.Contains(afterB.raw, "after remove") || !reflect.DeepEqual(afterB.body["tools"], firstRequest.body["tools"]) || !strings.Contains(afterB.raw, "Removed: Echo (namespace: remote-host)") {
		t.Fatalf("B lost frozen declarations or reminder: %s", afterB.raw)
	}
	waitSocketKind(t, observerB, "done")
	for id, want := range map[string]int{b: 1, c: 0} {
		history := string(h.history(t, id))
		if strings.Count(history, "Available tools (full schema)") != want || strings.Contains(history, "remote-marker") {
			t.Fatalf("unexpected tool reminders in %s: %s", id, history)
		}
	}
}
