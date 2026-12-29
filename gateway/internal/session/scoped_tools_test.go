package session

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func TestScopedBatchReleasesPromptWhileSuccessorsWait(t *testing.T) {
	q := newInbox()
	for _, id := range []string{"first", "second", "ordinary", "another"} {
		in := Input{Content: id, RequestID: id}
		if id == "first" || id == "second" {
			in.scope = &promptTools{requestID: id}
		}
		if err := q.enqueue(in); err != nil {
			t.Fatal(err)
		}
	}
	q.beginBatch()
	q.restoreBatch()
	for _, id := range []string{"first", "second"} {
		backing := q.queued
		batch := q.beginBatch()
		if len(batch) != 1 || batch[0].scope.requestID != id || !slices.Equal(q.commit(), []string{id}) {
			t.Fatalf("unexpected batch: %+v", batch)
		}
		if backing[0].scope != nil || batch[0].scope == nil {
			t.Fatal("the turn alone must retain the committed prompt's tools")
		}
	}
	q.beginBatch()
	if ids := q.commit(); !slices.Equal(ids, []string{"ordinary", "another"}) {
		t.Fatalf("ordinary inputs no longer batch together: %v", ids)
	}
}

func TestScopedToolsRecheckedAtCommitAndResolution(t *testing.T) {
	ctx := testContext(t)
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	var refs []any
	for _, entry := range registry.List() {
		refs = append(refs, entry.Ref)
	}
	cfg, issues := settings.Validate(map[string]any{
		"providers": []any{map[string]any{"name": "fixture", "base_url": "http://127.0.0.1:9", "api_key": "fixture", "models": []any{map[string]any{"name": "model"}}}},
		"agents":    []any{map[string]any{"name": "full", "model": "model", "tools": refs}, map[string]any{"name": "restricted", "model": "model", "tools": []any{"Read"}}},
	})
	if cfg == nil {
		t.Fatal(issues)
	}
	remote := tools.NewRemote(registry, nil)
	host, err := remote.Attach("owner", forkRemoteSender{})
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Drop(host, "closed")
	prompt := func(lifetime context.Context, sid, request string) Input {
		t.Helper()
		bindings, err := remote.ScopedTools(host, request, []tools.Declaration{{Name: "lookup", Parameters: json.RawMessage(`{"type":"object"}`)}}, func(string) {})
		if err != nil {
			t.Fatal(err)
		}
		in := Input{RequestID: request, Content: request}
		if err := in.SetScopedTools(lifetime, sid, slices.Concat(bindings, bindings)); !errors.Is(err, ErrInvalidInput) || !strings.Contains(err.Error(), "duplicate") || !strings.Contains(err.Error(), "lookup") {
			t.Fatalf("missing scoped duplicate diagnostic: %v", err)
		}
		if err := in.SetScopedTools(lifetime, sid, bindings); err != nil {
			t.Fatal(err)
		}
		return in
	}
	active := make(chan *Turn, 2)
	finish := make(chan struct{}, 2)
	service, _, _ := fileService(t, ctx, Options{Tools: registry, Config: func() *settings.Config { return cfg }, Run: func(ctx context.Context, turn *Turn) Result {
		active <- turn
		select {
		case <-finish:
		case <-ctx.Done():
		}
		return Result{}
	}})
	for _, name := range []string{"full", "restricted"} {
		if _, err := service.Create(ctx, CreateOptions{ID: &name, Template: &name}); err != nil {
			t.Fatal(err)
		}
	}
	for _, sid := range []string{"restricted", "other"} {
		target := "restricted"
		if sid == "other" {
			target = "full"
		}
		if err := service.Post(ctx, target, prompt(ctx, sid, "bad")); !errors.Is(err, ErrInvalidInput) {
			t.Fatalf("scope for %s accepted on %s: %v", sid, target, err)
		}
	}
	take := func() *Turn {
		t.Helper()
		select {
		case turn := <-active:
			return turn
		case <-ctx.Done():
			t.Fatal(ctx.Err())
			return nil
		}
	}
	lifetime, disconnect := context.WithCancel(ctx)
	defer disconnect()
	if err := service.Post(ctx, "full", prompt(lifetime, "full", "expired")); err != nil {
		t.Fatal(err)
	}
	first := take()
	if err := service.Post(ctx, "full", prompt(ctx, "full", "live")); err != nil {
		t.Fatal(err)
	}
	disconnect()
	if err := first.CommitInput(ctx); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("stale commit: %v", err)
	}
	finish <- struct{}{}
	second := take()
	if err := second.CommitInput(ctx); err != nil {
		t.Fatal(err)
	}
	if history, err := second.History(ctx); err != nil || len(history) != 1 || history[0].Text() != "live" {
		t.Fatalf("expired input survived: %+v %v", history, err)
	}
	if execution, err := second.Execution(ctx); err != nil || !execution.Tools.HasScopedTools() || len(execution.Declarations) != len(refs)+1 {
		t.Fatalf("lost private tools: %v", err)
	}
	if steered, err := second.Steer(ctx); steered || err != nil {
		t.Fatalf("scoped turn accepted steer: %v", err)
	}
	if _, err := service.Update(ctx, "full", UpdateOptions{Tools: ptr([]string{})}); err != nil {
		t.Fatal(err)
	}
	if _, err := second.Execution(ctx); !errors.Is(err, ErrInvalidInput) || !strings.Contains(err.Error(), "explicit tools list") {
		t.Fatalf("revoked scope usable: %v", err)
	}
	finish <- struct{}{}
}

func TestScopedBatchPreservesTheWholeOrdinaryPrefix(t *testing.T) {
	q := newInbox()
	for _, id := range []string{"one", "two", "private", "next"} {
		in := Input{Content: id, RequestID: id}
		if id == "private" {
			in.scope = &promptTools{requestID: id}
		}
		if err := q.enqueue(in); err != nil {
			t.Fatal(err)
		}
	}
	for _, want := range [][]string{{"one", "two"}, {"private"}, {"next"}} {
		q.beginBatch()
		if got := q.commit(); !slices.Equal(got, want) {
			t.Fatalf("unexpected prompt boundary: %v, want %v", got, want)
		}
	}
}
