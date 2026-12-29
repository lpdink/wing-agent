package app

import (
	"bytes"
	"context"
	"errors"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestDirectedFeedbackRejectionDoesNotConsumeTheNextAgentMessage(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	var started atomic.Bool
	h := startCoverageGateway(t, upstream, provider.OpenAI, func(ctx context.Context, d Dependencies) Services {
		generate := d.Generate
		d.Generate = func(ctx context.Context, name string, call provider.Call, emit func(provider.Frame)) (provider.Result, error) {
			if started.Swap(true) {
				return generate(ctx, name, call, emit)
			}
			ask := conversation.Block{
				Type: conversation.BlockToolUse, Name: "AskUserQuestion", ID: "pending",
				Input: []byte(`{"questions":[{"id":"color","header":"Color","question":"Which color?","options":[{"label":"blue"}]}]}`),
			}
			return provider.Result{Final: true, Blocks: []conversation.Block{ask}}, nil
		}
		return newServices(ctx, d)
	})
	id := h.create(t, "inbox", coverageFields{"tools": []string{"AskUserQuestion"}})
	ws := h.socket(t, "observer")
	h.subscribe(t, ws, id)
	h.post(t, "send", coverageMessage(id, "ask", "choose a color"))
	ask := ws.expect(t, "ask", "done", "error")
	h.json(t, "POST", "/api/session/interrupt", coverageFields{"session_id": []string{id}}, "", 422)
	h.json(t, "POST", "/api/session/release", coverageFields{"session_id": []string{id}}, "", 422)
	if status := h.json(t, "GET", "/api/session/status?session_id="+id, nil, "", 200); status["status"] != "waiting" {
		t.Fatal(status)
	}
	h.post(t, "interrupt", coverageFields{"session_id": id})
	settled := ws.expect(t, "ask_settled", "error")
	if settled["state"] != "interrupted" || settled["tool_call_id"] != ask["tool_call_id"] {
		t.Fatal(settled)
	}
	ws.expect(t, "interrupted", "error")
	input := coverageMessage(id, "report", "stale answer")
	input["tool_call_id"] = ask["tool_call_id"]
	rejection := h.json(t, "POST", "/api/session/send", input, "", 400)
	ws.send(t, input)
	frame := ws.expect(t, "error", "user_message_queued")
	if rejection["error"] != "bad_request" || frame["error_code"] != "feedback_waiter_inactive" ||
		frame["message"] != rejection["detail"] || frame["request_id"] != "report" || frame["session_id"] != id {
		t.Fatalf("directed feedback lost its rejection: HTTP %v WS %v", rejection, frame)
	}
	report := coverageMessage(id, "report", "verified outcome")
	report["origin_session_id"] = "reviewer"
	h.post(t, "send", report)
	committed := ws.expect(t, "user_message_committed", "error")
	ws.expect(t, "done", "error")
	request := coverageReceive(t, requests)
	window := string(coverageJSON(t, request["messages"]))
	if strings.Contains(window, "stale answer") || !strings.Contains(window, "reviewer") || !strings.Contains(window, "verified outcome") {
		t.Fatalf("wrong provider input: %s", window)
	}
	got := h.json(t, "GET", "/api/session/get?session_id="+id, nil, "", 200)
	messages := got["messages"].([]any)
	if len(messages) < 2 || bytes.Contains(coverageJSON(t, messages), []byte("stale answer")) {
		t.Fatal(messages)
	}
	reportMessage := messages[len(messages)-2].(coverageFields)
	if reportMessage["uuid"] != committed["message_uuid"] || reportMessage["sender"] != "agent" ||
		reportMessage["origin_session_id"] != "reviewer" || reportMessage["content"] != "verified outcome" {
		t.Fatalf("lost origin: %v %v", committed, reportMessage)
	}
}

func TestColdSessionResumeKeepsCreationSettingsAndRebindsTools(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	h := startCoverageGateway(t, upstream, provider.OpenAI, nil)
	workspace := t.TempDir()
	agent := coverageFields{"system_prompt": "original", "append_system_prompt": "instructions", "tools": []string{"Read"}, "yolo": false}
	view := h.json(t, "GET", "/api/settings/get", nil, "", 200)
	doc := view["values"].(coverageFields)
	defaults := doc["providers"].([]any)[0].(coverageFields)
	defaults["reasoning_effort"] = "high"
	defaults["extra_body"] = coverageFields{"enable_thinking": false}
	const id = "bound"
	target := coverageFields{"session_id": id}
	h.post(t, "create", coverageFields{"session_id": id, "agent": agent, "workspace": workspace})
	read := func(route string, status int) coverageFields {
		t.Helper()
		return h.json(t, "GET", "/api/session/"+route+"?session_id="+id, nil, "", status)
	}
	receipt := h.json(t, "POST", "/api/settings/set", coverageFields{"document": doc, "base": view["fingerprint"]}, "", 200)
	if receipt["ok"] != true || receipt["reload"].(coverageFields)["ok"] != true {
		t.Fatal(receipt)
	}
	preview := h.json(t, "POST", "/api/agent/resolve", coverageFields{"agent": agent, "workspace": workspace}, "", 200)
	info := read("info", 200)
	if info["thinking"] != false || info["reasoning_effort"] != "high" {
		t.Fatalf("stale defaults: %v", info)
	}
	for _, k := range []string{"api_url", "thinking", "reasoning_effort", "system_prompt", "tools"} {
		if !reflect.DeepEqual(info[k], preview[k]) {
			t.Fatalf("%s preview %v session %v", k, preview[k], info[k])
		}
	}
	bad := coverageFields{"tools": []string{"Read", "MissingTool"}}
	problem := h.json(t, "POST", "/api/agent/resolve", coverageFields{"agent": bad}, "", 400)
	if !strings.Contains(problem["detail"].(string), "MissingTool") {
		t.Fatal(problem)
	}
	h.json(t, "POST", "/api/session/update", coverageFields{"session_id": id, "title": "discard", "tools": bad}, "", 422)
	h.json(t, "POST", "/api/session/update", coverageFields{"session_id": id, "title": "discard", "tools": bad["tools"]}, "", 400)
	ws := h.socket(t, "session-reader")
	h.subscribe(t, ws, id)
	if got := h.json(t, "POST", "/api/session/release", target, "", 409); got["error"] != "conflict" {
		t.Fatal(got)
	}
	h.post(t, "send", coverageMessage(id, "initial", "remember this"))
	ws.expect(t, "done", "error")
	original := coverageReceive(t, requests)
	if original["enable_thinking"] != false || original["reasoning_effort"] != "high" {
		t.Fatal(original)
	}
	h.unsubscribe(t, ws, id)
	status := read("status", 200)
	if status["last_turn_subtype"] != "success" || status["last_turn_end"] == nil || status["status"] != "idle" {
		t.Fatal(status)
	}
	if h.post(t, "release", target)["released"] != true {
		t.Fatal("session was not evicted")
	}
	for _, route := range []string{"get", "info", "status"} {
		if got := read(route, 404); got["error"] != "not_found" {
			t.Fatalf("cold read %s: %v", route, got)
		}
	}
	if cwd, err := h.app.services.SessionWorkspace(t.Context(), id); err != nil || cwd != workspace {
		t.Fatalf("cold workspace: %q %v", cwd, err)
	}
	if h.post(t, "release", target)["released"] != false {
		t.Fatal("inspection hydrated the session")
	}
	h.json(t, "POST", "/api/session/resume", coverageFields{"agent": agent}, "", 422)
	h.json(t, "POST", "/api/session/resume", coverageFields{"session_id": id, "agent": []any{agent}}, "", 422)
	h.json(t, "POST", "/api/session/resume", coverageFields{"session_id": id, "agent": bad}, "", 400)
	if got := h.post(t, "release", target); got["released"] != true {
		t.Fatalf("expected a loaded session after tool validation failed: %v", got)
	}
	if got := read("status", 404); got["error"] != "not_found" {
		t.Fatalf("expected a cold session before applying overrides: %v", got)
	}
	overrides := coverageFields{"system_prompt": "discard", "yolo": true, "tools": []string{"Glob"}, "effort": "low"}
	resumed := h.post(t, "resume", coverageFields{"session_id": id, "agent": overrides})
	if resumed["workspace"] != workspace || !reflect.DeepEqual(read("status", 200), status) {
		t.Fatal(resumed)
	}
	info = read("info", 200)
	if info["session_name"] == "discard" || info["system_prompt"] != "original\n\ninstructions" ||
		info["yolo"] != false || info["reasoning_effort"] != "low" || !reflect.DeepEqual(info["tools"], []any{"Glob"}) {
		t.Fatal(info)
	}
	sync := h.subscribe(t, ws, id)
	if got := read("get", 200); !reflect.DeepEqual(got["agent"], sync["agent"]) || !reflect.DeepEqual(got["messages"], sync["messages"]) {
		t.Fatalf("HTTP and WS disagree: %v %v", got, sync)
	}
	h.post(t, "send", coverageMessage(id, "next", "continue"))
	ws.expect(t, "done", "error")
	next := coverageReceive(t, requests)
	// The declaration prefix stays cached. The reminder carries the active tool change.
	messages := next["messages"].([]any)
	reminder := messages[len(messages)-2].(coverageFields)["content"].(string)
	if !reflect.DeepEqual(next["tools"], original["tools"]) || !strings.Contains(reminder, "Removed: Read") ||
		!strings.Contains(reminder, "Added: Glob") || next["reasoning_effort"] != "low" ||
		!reflect.DeepEqual(messages[0], original["messages"].([]any)[0]) {
		t.Fatalf("unexpected provider binding after resume: %v", messages)
	}
}

func TestAuxiliaryGenerationFailuresKeepTheMainConversation(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	var count atomic.Int32
	h := startCoverageGateway(t, upstream, provider.OpenAI, func(ctx context.Context, d Dependencies) Services {
		generate := d.Generate
		d.Generate = func(ctx context.Context, name string, call provider.Call, emit func(provider.Frame)) (provider.Result, error) {
			switch count.Add(1) {
			case 2:
				return provider.Result{}, context.DeadlineExceeded
			case 3, 4:
				return provider.Result{}, errors.New("model unavailable")
			}
			return generate(ctx, name, call, emit)
		}
		return newServices(ctx, d)
	})
	id := h.create(t, "auxiliary", coverageFields{})
	ws := h.socket(t, "auxiliary-reader")
	h.subscribe(t, ws, id)
	h.post(t, "send", coverageMessage(id, "seed", "retain this"))
	ws.expect(t, "done", "error")
	coverageReceive(t, requests)
	before := h.history(t, id)
	target := coverageFields{"session_id": id}
	h.json(t, "POST", "/api/session/compact", coverageFields{"session_id": id, "instruction": []string{"discard"}}, "", 422)
	h.json(t, "POST", "/api/session/aside", target, "", 422)
	malformed := []byte(`{"session_id":"auxiliary","content":"\ud800"}`)
	msg := h.request(t, "POST", "/api/session/aside", malformed, "application/json", "", 400)
	if !bytes.Contains(msg, []byte("aside question must be UTF-8")) {
		t.Fatalf("unexpected aside error: %s", msg)
	}
	if got := h.json(t, "POST", "/api/session/compact", target, "", 504); got["error"] != "gateway_timeout" {
		t.Fatal(got)
	}
	if got := h.json(t, "POST", "/api/session/compact", target, "", 500); got["detail"] != "compact failed: model unavailable" {
		t.Fatal(got)
	}
	question := coverageMessage(id, "question", "side question")
	if got := h.json(t, "POST", "/api/session/aside", question, "", 500); got["detail"] != "aside failed: model unavailable" {
		t.Fatal(got)
	}
	if failed := ws.expect(t, "aside_failed", "aside_done"); failed["request_id"] != "question" {
		t.Fatal(failed)
	}
	answer := h.post(t, "aside", coverageFields{"session_id": id, "content": "try again"})
	requestID, _ := answer["request_id"].(string)
	done := ws.expect(t, "aside_done", "aside_failed")
	if answer["content"] != "reply" || requestID == "" || requestID != done["request_id"] {
		t.Fatalf("retry lost correlation: %v %v", answer, done)
	}
	coverageReceive(t, requests)
	if !bytes.Equal(before, h.history(t, id)) {
		t.Fatal("auxiliary work mutated history")
	}
	h.post(t, "send", coverageMessage(id, "next", "continue"))
	ws.expect(t, "done", "error")
	assertCoverageUserTexts(t, coverageReceive(t, requests), "retain this", "continue")
}

func TestArchiveRoutesKeepFilesAndBranchTargetsFrozenUntilRestore(t *testing.T) {
	upstream, _ := coverageProvider(t, provider.OpenAI, false)
	h := startCoverageGateway(t, upstream, provider.OpenAI, nil)
	id := h.create(t, "frozen", coverageFields{})
	ws := h.socket(t, "frozen-reader")
	h.subscribe(t, ws, id)
	h.post(t, "send", coverageMessage(id, "first", "archive this"))
	ws.expect(t, "done", "error")
	h.unsubscribe(t, ws, id)
	before := h.history(t, id)
	target := coverageFields{"session_id": id}
	image := coveragePNG(t, 18)
	ref := h.upload(t, id, image)
	mediaPath := "/api/session/media?session_id=" + id
	download := mediaPath + "&media_id=" + ref["id"].(string)
	fork := coverageFields{"source_session_id": id, "target_uuid": "current"}
	anchor := h.json(t, "GET", "/api/session/branches?session_id="+id, nil, "", 200)["targets"].([]any)[0]
	h.json(t, "POST", "/api/session/fork", coverageFields{"source_session_id": id, "target_uuid": anchor}, "", 422)
	h.json(t, "POST", "/api/session/rewind", coverageFields{"session_id": id, "target_uuid": anchor}, "", 422)
	h.json(t, "POST", "/api/session/rewind", coverageFields{"session_id": id, "target_uuid": "gone"}, "", 400)
	if got := h.post(t, "archive", target); got["changed"] != true {
		t.Fatal(got)
	}
	archived := func(method, path string, body any) {
		t.Helper()
		problem := h.json(t, method, path, body, "", 404)
		if problem["error"] != "session_archived" || !strings.Contains(problem["detail"].(string), "restore") {
			t.Fatalf("%s: %v", path, problem)
		}
	}
	archived("GET", download, nil)
	archived("POST", mediaPath, coverageFields{})
	archived("POST", "/api/terminal/create", coverageFields{"session_id": id, "cols": 80, "rows": 24})
	archived("POST", "/api/session/interrupt", target)
	archived("POST", "/api/session/aside", coverageMessage(id, "aside", "hidden?"))
	archived("POST", "/api/session/fork", fork)
	if got := h.json(t, "GET", "/api/session/list", nil, "", 200)["sessions"].([]any); len(got) != 0 {
		t.Fatal(got)
	}
	h.post(t, "archive", coverageFields{"session_id": id, "archived": false})
	if got := h.request(t, "GET", download, nil, "", "", 200); !bytes.Equal(got, image) {
		t.Fatal("restored image differs")
	}
	if h.post(t, "release", target)["released"] != false {
		t.Fatal("media read loaded the restored conversation")
	}
	h.post(t, "resume", target)
	missing := coverageFields{"source_session_id": id, "target_uuid": "gone"}
	problem := h.json(t, "POST", "/api/session/fork", missing, "", 404)
	if problem["error"] != "branch_target_not_found" || problem["detail"] != `UUID "gone" not found in history` {
		t.Fatal(problem)
	}
	child := h.post(t, "fork", fork)["session_id"].(string)
	if child == id || child == "" {
		t.Fatal(child)
	}
	if !bytes.Equal(h.history(t, id), before) {
		t.Fatal("archive round trip modified the source history")
	}
}
