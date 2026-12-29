package app

import (
	"bytes"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestScopedSocketOwnsCallsAcrossProviderRounds(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, true)
	h := startCoverageGateway(t, upstream, provider.OpenAI, nil)
	view := h.json(t, "GET", "/api/settings/get", nil, "", 200)
	doc := view["values"].(coverageFields)
	var refs []string
	for _, entry := range h.app.tools.List() {
		refs = append(refs, entry.Ref)
	}
	doc["agents"].([]any)[0].(coverageFields)["tools"] = refs
	if got := h.json(t, "POST", "/api/settings/set", coverageFields{"document": doc, "base": view["fingerprint"]}, "", 200); got["ok"] != true {
		t.Fatal(got)
	}
	id := h.create(t, "scoped-socket", nil)
	owner := h.socket(t, "owner")
	observer := h.socket(t, "observer")
	h.subscribe(t, observer, id)
	msg := coverageMessage(id, "private", "use echo")
	schema := coverageFields{"type": "object", "properties": coverageFields{"label": coverageFields{"type": "string"}}}
	spec := coverageFields{"name": "Echo", "input_schema": schema, "description": "only this prompt"}
	for _, invalid := range [][]coverageFields{{spec, spec}, {{"name": "Read", "input_schema": schema}}, {{"name": "Echo"}}} {
		msg["scoped_tools"] = invalid
		owner.send(t, msg)
		if rejected := owner.read(t); rejected["type"] != "error" || rejected["request_id"] != "private" || rejected["status_code"] != float64(400) {
			t.Fatalf("accepted invalid scope: %+v", rejected)
		}
	}
	msg["scoped_tools"] = []coverageFields{spec}
	owner.send(t, msg)
	for range 2 {
		call := owner.read(t)
		if call["type"] != "tool_call_request" || call["name"] != "Echo" || call["session_id"] != id || call["request_id"] != "private" {
			t.Fatalf("misrouted: %+v", call)
		}
		owner.send(t, coverageFields{"type": "tool_call_result", "call_id": call["call_id"], "result": call["arguments"].(coverageFields)["label"]})
	}
	observer.expect(t, "done", "error", "tool_call_request")
	observer.send(t, coverageMessage(id, "plain", "continue"))
	observer.expect(t, "done", "error", "tool_call_request")
	for i := range 3 {
		body := coverageReceive(t, requests)
		var matches int
		for _, item := range body["tools"].([]any) {
			fn := item.(coverageFields)["function"].(coverageFields)
			if fn["name"] == "Echo" {
				matches++
				if !reflect.DeepEqual(fn["parameters"], schema) || fn["description"] != spec["description"] {
					t.Fatalf("changed schema: %+v", fn)
				}
			}
		}
		if (i < 2 && matches != 1) || (i == 2 && matches != 0) {
			t.Fatalf("provider request %d: got %d scoped declarations", i, matches)
		}
	}
	if bytes.Contains(h.history(t, id), []byte("only this prompt")) {
		t.Fatal("private declaration in history")
	}
}
