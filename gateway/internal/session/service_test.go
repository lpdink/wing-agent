package session

import (
	"context"
	"encoding/json"
	"math"
	"path/filepath"
	"reflect"
	"strings"

	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func serviceConfig(t testing.TB) *settings.Config {
	t.Helper()
	config, issues := settings.Validate(map[string]any{
		"providers": []any{map[string]any{"name": "probe", "base_url": "http://127.0.0.1:9", "api_key": "test", "models": []any{map[string]any{"name": "model"}}}},
		"agents":    []any{map[string]any{"name": "probe-agent", "model": "model", "system_prompt": "test prompt", "tools": []any{}}},
	})
	if config == nil {
		t.Fatalf("invalid test configuration: %+v", issues)
	}
	return config
}

func TestExecutionChecksVisionForBoundProviderAndModel(t *testing.T) {
	cfg := serviceConfig(t)
	model, err := cfg.RequireModel("model")
	if err != nil {
		t.Fatal(err)
	}
	model.Spec.Capabilities.Vision = true
	for _, tc := range []struct {
		provider, name string
		config         *settings.Config
	}{
		{"probe", "model", cfg},
		{"removed", "model", cfg},
		{"probe", "removed", cfg},
		{"probe", "model", nil},
	} {
		b := binding{model: model}
		b.model.ProviderName, b.model.Name = tc.provider, tc.name
		m := &managedSession{service: NewService(t.Context(), Options{Config: func() *settings.Config { return tc.config }})}
		if b.execution(m).Model.Spec.Capabilities.Vision {
			t.Errorf("%s/%s (config available: %t) kept stale vision capability", tc.provider, tc.name, tc.config != nil)
		}
	}
}

func TestServiceColdResumeContinuesConfirmedHistory(t *testing.T) {
	ctx := testContext(t)
	root := filepath.Join(t.TempDir(), "sessions")
	config := serviceConfig(t)
	openService := func() (*Service, *storage.FileStore) {
		t.Helper()
		store, err := storage.NewFile(root)
		if err != nil {
			t.Fatal(err)
		}
		service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }, Run: func(ctx context.Context, turn *Turn) Result {
			if err := turn.CommitInput(ctx); err != nil {
				return Result{Err: err}
			}
			window, err := turn.History(ctx)
			if err != nil {
				return Result{Err: err}
			}
			exec, err := turn.Execution(ctx)
			if err != nil {
				return Result{Err: err}
			}
			text := exec.System.Compose().Text() + ": " + window[len(window)-1].Text()
			return Result{Text: text, Rounds: 1, Err: turn.Commit(ctx, []conversation.Message{{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: text}}}})}
		}})
		t.Cleanup(func() { _ = service.Close(context.Background()) })
		return service, store
	}

	id := "checkpoint"
	a, store := openService()
	if _, err := a.Create(ctx, CreateOptions{ID: &id, Override: Override{AppendSystemPrompt: ptr("kept")}}); err != nil {
		t.Fatal(err)
	}
	subscribe := func(s *Service, replay bool) chan Event {
		t.Helper()
		events := make(chan Event, 20)
		if err := s.Subscribe(ctx, ctx, id, "test", replay, nil, func(batch ...Event) bool {
			for _, e := range batch {
				events <- e
			}
			return true
		}); err != nil {
			t.Fatal(err)
		}
		return events
	}
	finish := func(events chan Event) {
		t.Helper()
		for _, kind := range []string{"delivered", "user_message_queued", "user_message_committed", "user_message_accepted", "turn_started", "turn_result", "done"} {
			e := nextEvent(t, ctx, events, kind)
			if conversation.EventPersists(kind) && e.UUID == "" {
				t.Fatalf("%s has no persisted UUID", kind)
			}
		}
	}

	events := subscribe(a, false)
	nextEvent(t, ctx, events, "session_init")
	nextEvent(t, ctx, events, "context_stats")
	if err := a.Post(ctx, id, Input{Content: "first", RequestID: "first"}); err != nil {
		t.Fatal(err)
	}
	finish(events)
	before, err := a.Get(ctx, id)
	if err != nil || len(before.Replay) != 2 || before.Replay[1].Content != "test prompt\n\nkept: first" || before.Replay[1].TurnResult == nil {
		t.Fatalf("warm replay: %+v, %v", before.Replay, err)
	}
	if err := a.Close(ctx); err != nil {
		t.Fatal(err)
	}
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	var previous string
	if err := log.Scan(func(row json.RawMessage) bool {
		var fields struct {
			UUID   string `json:"uuid"`
			Parent string `json:"parent_uuid"`
		}
		if err := json.Unmarshal(row, &fields); err != nil || fields.Parent != previous || fields.UUID == "" {
			t.Errorf("broken physical record after %q: %s, %v", previous, row, err)
		}
		previous = fields.UUID
		return true
	}); err != nil {
		t.Fatal(err)
	}

	b, _ := openService()
	after, err := b.Resume(ctx, id, Override{})
	if err != nil || !reflect.DeepEqual(after.Replay, before.Replay) || after.Metadata.Usage.Turns != 1 {
		t.Fatalf("cold replay: %+v, %v", after.Replay, err)
	}
	events = subscribe(b, true)
	if replay := nextEvent(t, ctx, events, "sync_session").Data.(Snapshot).Replay; !reflect.DeepEqual(replay, before.Replay) {
		t.Fatalf("cold subscription replay: %+v", replay)
	}
	nextEvent(t, ctx, events, "session_init")
	nextEvent(t, ctx, events, "context_stats")
	if err := b.Post(ctx, id, Input{Content: "second", RequestID: "second"}); err != nil {
		t.Fatal(err)
	}
	finish(events)
	after, err = b.Get(ctx, id)
	if err != nil || len(after.Messages) != 4 || after.Messages[2].ParentUUID != previous || after.Metadata.Usage.UserMessages != 2 {
		t.Fatalf("resumed append: %+v, %v", after.Messages, err)
	}
}

func TestTurnResultKeepsPublicUsageKeys(t *testing.T) {
	event := Event{Type: "turn_result", Data: Result{Usage: conversation.Usage{PromptTokens: 13, CompletionTokens: 7, CachedTokens: 3}}}
	var actual map[string]int64
	if err := json.Unmarshal(event.Wire()["usage"], &actual); err != nil {
		t.Fatal(err)
	}
	want := map[string]int64{"input_tokens": 13, "output_tokens": 7, "cached_tokens": 3}
	if !reflect.DeepEqual(actual, want) {
		t.Fatalf("turn_result.usage = %v, want %v", actual, want)
	}
}

func TestCompactReceiptAndLiveEventPreserveJSONIntegerTokens(t *testing.T) {
	for _, exponent := range []int{308, 309} {
		usage := conversation.Usage{}
		exact := "1" + strings.Repeat("0", exponent)
		usage.SetTokenCounts(json.Number(exact), "7", "0")
		if usage.PromptTokens != 0 || usage.CompletionTokens != 7 {
			t.Fatalf("arithmetic projection = %+v", usage)
		}
		result := CompactResult{usage.PromptTokenCount(), usage.CompletionTokenCount()}
		body, err := json.Marshal(struct {
			OK bool `json:"ok"`
			CompactResult
		}{true, result})
		if err != nil || string(body) != `{"ok":true,"original_tokens":`+exact+`,"compressed_tokens":7}` {
			t.Fatalf("compaction receipt = %s, %v", body, err)
		}
		wire := (Event{Type: "compact_done", Data: result}).Wire()
		if string(wire["original_tokens"]) != exact || string(wire["compressed_tokens"]) != "7" {
			t.Fatalf("live compaction token counts = %+v", wire)
		}
	}
}

func TestSessionUsageSaturatesFieldsIndependently(t *testing.T) {
	st := state{lastUsageFlush: time.Now(), managed: &managedSession{metadata: storage.Metadata{Usage: &storage.SessionUsage{PromptTokens: math.MaxInt64 - 2, CompletionTokens: 3}}}}
	st.recordLLMUsage(7, 7, 0, 0)
	got := st.managed.metadata.Usage
	if got.PromptTokens != math.MaxInt64 || got.CompletionTokens != 10 || got.LLMCalls != 1 {
		t.Fatalf("saturated usage = %+v", got)
	}
}

func TestContextStatsAlwaysIncludesSystemPromptParts(t *testing.T) {
	event := Event{Type: "context_stats", Data: map[string]int{"message_count": 1, "total_tokens": 12}}
	if raw := event.Wire()["system_prompt_parts"]; string(raw) != "[]" {
		t.Fatalf("context stats system_prompt_parts = %s", raw)
	}
}

func TestEventSubscriberCountDoesNotIncludeConnections(t *testing.T) {
	ctx := testContext(t)
	unconfigured, _, _ := fileService(t, ctx, Options{})
	if unconfigured.EventSubscriberCount() != 0 {
		t.Fatal("missing process dispatcher was counted")
	}
	service, _, _ := fileService(t, ctx, Options{OnEvent: func(Event) {}})
	if _, err := service.Create(ctx, CreateOptions{ID: ptr("watchable")}); err != nil {
		t.Fatal(err)
	}
	serviceWatcher(t, ctx, service, "watchable", "first")
	serviceWatcher(t, ctx, service, "watchable", "second")
	if service.EventSubscriberCount() != 1 {
		t.Fatal("session observers affected process dispatcher count")
	}
	service.Unsubscribe(ctx, "watchable", "first")
	service.Unsubscribe(ctx, "watchable", "second")
	if service.EventSubscriberCount() != 1 {
		t.Fatal("unsubscribing removed the process dispatcher")
	}
}
