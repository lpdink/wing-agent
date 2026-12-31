package app

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

const (
	httpWireTemplateFile = "settings_get_wire.json"
	httpWireForkFile     = "session_fork_errors_wire.json"
	httpWireActive       = "20260102-030405-a1b2c3d4"
	httpWireLegacy       = "20251231-235959-ffffffff"
	httpWireParent       = "20260101-000000-00000000"
	httpWireCreated      = "2026-01-02T03:04:05.123456"
	httpWireInteracted   = "2026-01-02T04:05:06.789012"
	httpWireTagged       = "2026-01-02T04:00:00.000001"
	httpWireEnd          = "2026-01-02T05:06:07.123456"
)

func httpWireSessions(t *testing.T) map[string]any {
	// Relative resource patterns keep prompt paths independent of the checkout.
	t.Chdir(t.TempDir())
	for path, data := range map[string]string{
		"rules.md": "Preserve the contract.",
		"SKILL.md": "---\nname: fixture-skill\ndescription: Fixture skills\n---\nRead the contract.\n",
		"config.yaml": `providers:
  - name: draft-provider
    protocol: openai
    base_url: http://provider.invalid/v1
    api_key: fixture
    reasoning_effort: medium
    models:
      - name: draft-model-call
        id: draft-model-id
        display_name: Resolved Draft Model
        context_window_tokens: 200000
        keep_recent_tokens: 30000
        capabilities: {vision: true}
      - name: qwen4-max
        id: qmodel_latest
        display_name: Qwen4-Max
agents:
  - name: draft-default
    default: true
    model: draft-model-id
    tools: [Read]
    system_prompt: Fixture system prompt
    skills: [SKILL.md]
    rules: [rules.md]
  - name: default
    model: qmodel_latest
    skills: []
    rules: []
  - name: contract
    model: qmodel_latest
    tools: [Bash, Read]
    system_prompt: You are the contract fixture
    skills: [SKILL.md]
    rules: [rules.md]
`,
	} {
		if err := os.WriteFile(path, []byte(data), 0600); err != nil {
			t.Fatal(err)
		}
	}
	boot := settings.Boot("config.yaml")
	if !boot.OK() {
		t.Fatal(boot.Problems)
	}
	a := &App{tools: tools.NewRegistry(), pool: &provider.Pool{}}
	if err := tools.InstallBuiltins(a.tools); err != nil {
		t.Fatal(err)
	}
	a.state.Store(&state{config: boot.Config})
	root := t.TempDir()
	files, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	config := func() *settings.Config { return boot.Config }
	accepted := make(chan []conversation.Message, 1)
	service := session.NewService(t.Context(), session.Options{
		File: files, Config: config, Tools: a.tools,
		Run: func(ctx context.Context, turn *session.Turn) session.Result {
			if err := turn.CommitInput(ctx); err != nil {
				return session.Result{Err: err}
			}
			history, err := turn.History(ctx)
			accepted <- history
			return session.Result{Err: err}
		},
		Summarize: func(context.Context, session.CompactRequest) (session.Summary, error) {
			return session.Summary{Text: "<summary>tool result</summary>", Usage: httpWireLargeUsage()}, nil
		},
		RunAside: func(_ context.Context, req session.AsideRequest, _ func(string, string)) (session.AsideResult, error) {
			if req.SessionID == httpWireNumbersID {
				return session.AsideResult{Content: "large counts", ToolsIgnored: []string{}, Usage: httpWireLargeUsage()}, nil
			}
			return session.AsideResult{
				Content: "because the fixture is stale", StopReason: new("end_turn"), ToolsIgnored: []string{"Bash"},
				Usage:         conversation.Usage{PromptTokens: 1200, CompletionTokens: 80, CachedTokens: 1000},
				CacheExpected: new(int64(1000)), CacheVerdict: "hit", DurationMS: 1234,
			}, nil
		},
	})
	defer func() {
		if err := service.Close(t.Context()); err != nil {
			t.Error(err)
		}
	}()
	transport := &sessionTransport{ctx: t.Context(), service: service, config: config}
	wire := httpapi.New(httpapi.Options{
		SessionList: transport, Sessions: transport, SessionFiles: transport,
		Register: func(router *httpapi.Router) {
			a.register(router)
			transport.register(router)
		},
	})
	defer wire.Close()
	server := httptest.NewServer(wire)
	defer server.Close()
	h := coverageGateway{base: server.URL, client: &http.Client{Timeout: 10 * time.Second}}
	get := func(path string) string { return string(h.request(t, "GET", "/api/session/"+path, nil, "", "", 200)) }
	create := httpWireRequest(t, session.CreateOptions{
		ID: new(httpWireActive), Template: new("default"),
		Workspace: new("/tmp/contract-ws"), Title: new("p-46 proposal title"),
	})
	created := h.request(t, "POST", "/api/session/create", create, "application/json", "", 200)
	if _, err := service.Release(t.Context(), httpWireActive); err != nil {
		t.Fatal(err)
	}
	meta := storage.Metadata{
		SessionName: new("contract-active"), TemplateName: new("contract"), ParentSessionID: new(httpWireParent),
		Workspace: new("contract-ws"),
		Creation:  &storage.SessionCreation{CreatedAt: httpWireCreated}, LastInteraction: new(httpWireInteracted),
		LastTurnEnd: new(httpWireInteracted), LastTurnSubtype: new("success"),
		Tags: []string{"pin"}, TagMeta: map[string]storage.TagMeta{"pin": {AddedAt: new(httpWireTagged)}}, ReasoningEffort: new("high"),
		Usage: &storage.SessionUsage{
			UserMessages: 4, HumanMessages: 1, LLMCalls: 8, ToolCalls: 7, Turns: 3,
			PromptTokens: 123456, CompletionTokens: 7890, CachedTokens: 65536,
			LLMTimeMS: 1234567, ToolTimeMS: 23456,
		},
	}
	if err := files.SaveMetadata(httpWireActive, meta); err != nil {
		t.Fatal(err)
	}
	if err := files.SaveMetadata(httpWireLegacy, storage.Metadata{SessionName: new("legacy-no-creation")}); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Resume(t.Context(), httpWireActive, session.Override{}); err != nil {
		t.Fatal(err)
	}
	list := get("list")
	snapshot := httpWireSnapshot(t, h)
	if _, err := service.Release(t.Context(), httpWireActive); err != nil {
		t.Fatal(err)
	}
	meta.Workspace = nil
	meta.LastTurnEnd, meta.LastTurnSubtype = new(httpWireEnd), new("error_during_execution")
	if err := files.SaveMetadata(httpWireActive, meta); err != nil {
		t.Fatal(err)
	}
	httpWireHistory(t, files)
	for _, id := range []string{httpWireActive, httpWireLegacy} {
		if _, err := service.Resume(t.Context(), id, session.Override{}); err != nil {
			t.Fatal(err)
		}
	}
	// Load the relative resources before switching to a stable absolute workdir.
	if _, err := service.Update(t.Context(), httpWireActive, session.UpdateOptions{Workspace: new("/")}); err != nil {
		t.Fatal(err)
	}
	info := get("info?session_id=" + httpWireActive)
	legacy := get("info?session_id=" + httpWireLegacy)
	status := get("status?session_id=" + httpWireActive)
	question := coverageMessage(httpWireActive, "req-contract-aside-1", "why is the build red?")
	aside := h.request(t, "POST", "/api/session/aside", coverageJSON(t, question), "application/json", "", 200)
	drafts, resolved := httpWireDrafts(t, h, accepted)
	return map[string]any{
		httpWireNumbersFile:         httpWireNumbers(t, h, files),
		httpWireForkFile:            httpWireForkErrors(t, h, files),
		"session_list_wire.json":    map[string]string{"list_response": list, "snapshot": snapshot},
		"session_info_wire.json":    map[string]string{"info_response": info, "info_response_legacy": legacy},
		"session_status_wire.json":  map[string]string{"status_response": status},
		"session_create_wire.json":  map[string]string{"create_response": string(created)},
		"aside_response_wire.json":  map[string]string{"aside_response": string(aside)},
		"draft_requests_v2.json":    drafts,
		"resolved_agent_v2.json":    resolved,
		"memory_settings_wire.json": httpWireSettings(t, h),
		httpWireTemplateFile:        httpWireTemplate(t),
	}
}

func httpWireTemplate(t *testing.T) map[string]json.RawMessage {
	const path = "initial.yaml"
	boot := settings.Boot(path)
	if boot.Reason != settings.TemplateCreated {
		t.Fatal(boot.Detail)
	}
	a := &App{docs: settings.NewStore(path)}
	a.setSetup(boot.Problems)
	wire := httpapi.New(httpapi.Options{Register: a.register})
	defer wire.Close()
	server := httptest.NewServer(wire)
	defer server.Close()
	h := coverageGateway{base: server.URL, client: server.Client()}
	get := func() json.RawMessage { return h.request(t, "GET", "/api/settings/get", nil, "", "", 200) }
	initial := get()
	if err := os.WriteFile(path, []byte("# team profile\nproviders: []\nagents: []\nteam: sandbox\n"), 0600); err != nil {
		t.Fatal(err)
	}
	return map[string]json.RawMessage{"initial": initial, "edited": get()}
}

func httpWireForkErrors(t *testing.T, h coverageGateway, files *storage.FileStore) map[string]json.RawMessage {
	const id = "fork-source"
	const eventID = "turn-done"
	// A stable event ID lets the fixture retain the full detail from the real route.
	plan, err := conversation.NewChain(nil).PlanAppend([]conversation.Node{
		{Event: &conversation.Event{Type: "done", UUID: eventID}},
	}, func() string { return "fork-request" }, httpWireInteracted)
	if err != nil {
		t.Fatal(err)
	}
	rows, err := plan.Records()
	if err != nil {
		t.Fatal(err)
	}
	log, err := files.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	result, err := log.AppendBatch([]json.RawMessage{coverageJSON(t, rows[0])})
	log.Seal()
	if err != nil || result != storage.Committed {
		t.Fatalf("seed fork event: %v, %v", result, err)
	}
	fork := func(source, target string) json.RawMessage {
		body := coverageJSON(t, coverageFields{"source_session_id": source, "target_uuid": target})
		return h.request(t, "POST", "/api/session/fork", body, "application/json", "", http.StatusNotFound)
	}
	unloaded := fork(id, eventID)
	h.post(t, "resume", coverageFields{"session_id": id})
	return map[string]json.RawMessage{
		"unloaded_source": unloaded,
		"missing_source":  fork("missing-source", eventID),
		"event_target":    fork(id, eventID),
		"missing_target":  fork(id, " missing "),
	}
}

func httpWireHistory(t *testing.T, files *storage.FileStore) {
	messages := make([]conversation.Message, 7)
	for i := range 6 {
		messages[i] = conversation.Message{Role: conversation.RoleUser, Content: new("question")}
	}
	messages[6] = conversation.Message{Role: conversation.RoleAssistant,
		Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "answer"}},
		Usage:  &conversation.Usage{PromptTokens: 4321},
	}
	httpWireSaveHistory(t, files, httpWireActive, messages)
}

func httpWireSaveHistory(t *testing.T, files *storage.FileStore, id string, messages []conversation.Message) {
	log, err := files.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	var lines []json.RawMessage
	var parent string
	for i, msg := range messages {
		msg.UUID, msg.ParentUUID, msg.Timestamp = fmt.Sprintf("%032x", i+1), parent, httpWireInteracted
		record, err := conversation.EncodeNode(conversation.Node{Message: &msg}, "")
		if err != nil {
			t.Fatal(err)
		}
		line, err := conversation.EncodeRecord(record)
		if err != nil {
			t.Fatal(err)
		}
		lines = append(lines, line)
		parent = msg.UUID
	}
	if result, err := log.AppendBatch(lines); err != nil || result != storage.Committed {
		t.Fatalf("seed history: %v %v", result, err)
	}
}

func httpWireSnapshot(t *testing.T, h coverageGateway) string {
	conn, _, err := websocket.DefaultDialer.DialContext(t.Context(), "ws"+strings.TrimPrefix(h.base, "http")+"/ws", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	hello := coverageSocket{conn: conn}.read(t)
	req := coverageFields{"generation": 1, "token": hello["session_list_token"]}
	return string(h.request(t, "POST", "/api/session/list/subscribe", coverageJSON(t, req), "application/json", hello["client_id"].(string), 200))
}

func httpWireDrafts(t *testing.T, h coverageGateway, accepted <-chan []conversation.Message) (map[string]json.RawMessage, json.RawMessage) {
	drafts := map[string]json.RawMessage{}
	post := func(key, path string, req any) json.RawMessage {
		drafts[key] = httpWireRequest(t, req)
		return h.request(t, "POST", "/api/"+path, drafts[key], "application/json", "", 200)
	}
	baseline := post("resolve_baseline", "agent/resolve", resolveAgentRequest{})
	override := resolveAgentRequest{
		Template: new("draft-default"), Agent: session.Override{Effort: new("high")},
		Thinking: new(false), Workspace: new("fixture"),
	}
	drafts["resolved_override"] = post("resolve_override", "agent/resolve", override)
	// Baseline lets the server choose a random ID. Pin the ID on the second
	// request to capture the entire create -> info -> upload -> send sequence.
	created := post("create_baseline", "session/create", session.CreateOptions{})
	var receipt struct {
		ID string `json:"session_id"`
	}
	if err := json.Unmarshal(created, &receipt); err != nil || receipt.ID == "" {
		t.Fatalf("baseline create: %s", created)
	}
	const id = "fixture-session"
	drafts["created_override"] = post("create_override", "session/create", session.CreateOptions{
		ID: new(id), Template: override.Template, Override: override.Agent,
		Thinking: override.Thinking, Workspace: override.Workspace,
	})
	drafts["session_info"] = h.request(t, "GET", "/api/session/info?session_id="+id, nil, "", "", 200)
	ref := h.upload(t, id, coveragePNG(t, 42))
	message := coverageMessage(id, "fixture-request", "first message")
	message["media"] = []coverageFields{ref}
	drafts["sent"] = post("send", "session/send", message)
	select {
	case history := <-accepted:
		if len(history) != 1 || history[0].Text() != "first message" || len(history[0].Media) != 1 || history[0].Media[0].ID != ref["id"] {
			t.Fatalf("draft history: %+v", history)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("draft send did not reach the turn")
	}
	return drafts, baseline
}

func httpWireSettings(t *testing.T, h coverageGateway) json.RawMessage {
	var schema struct {
		Root struct {
			Children []json.RawMessage `json:"children"`
		} `json:"root"`
	}
	raw := h.request(t, "GET", "/api/settings/schema", nil, "", "", 200)
	if err := json.Unmarshal(raw, &schema); err != nil {
		t.Fatal(err)
	}
	for _, child := range schema.Root.Children {
		var key struct {
			Key string `json:"key"`
		}
		if err := json.Unmarshal(child, &key); err != nil {
			t.Fatal(err)
		}
		if key.Key == "memory" {
			return child
		}
	}
	t.Fatal("missing memory settings")
	return nil
}
