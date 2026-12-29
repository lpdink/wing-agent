package session

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestUncertainHistoryEditsKeepTheConfirmedWindowUntilRetry(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	store := &faultStore{Backend: file}
	service := coverageService(t, ctx, Options{
		File: store, Config: coverageCompactionConfig(t),
		Summarize: func(context.Context, CompactRequest) (Summary, error) {
			return Summary{Text: "<summary>retained</summary>"}, nil
		},
	})
	const id = "retry-edits"
	seedHistory(t, root, id, `{}`,
		`{"uuid":"u","role":"user","content":"original"}`,
		`{"uuid":"a","role":"assistant","parent_uuid":"u","content_blocks":[{"type":"text","text":"reply"}]}`,
		`{"uuid":"target","role":"user","parent_uuid":"a","content":"draft"}`)
	before, events := coverageSubscription(t, ctx, service, id, "reader")
	assertRefresh := func() {
		t.Helper()
		if got := len(events); got != 1 {
			t.Fatalf("expected exactly one history refresh, got %d events", got)
		}
		snap := nextEvent(t, ctx, events, "session_history_refreshed").Data.(Snapshot)
		if !reflect.DeepEqual(snap.Replay, before.Replay) || snap.Draft != nil || snap.Stats.MessageCount != 3 {
			t.Fatalf("published unconfirmed edit: %+v", snap.Replay)
		}
	}
	store.enabled.Store(true)
	if draft, err := service.Rewind(ctx, id, "target"); !errors.Is(err, ErrUncertainHistory) || draft != nil {
		t.Fatalf("uncertain rewind: %v, %v", draft, err)
	}
	assertRefresh()
	if _, err := service.Compact(ctx, id, ""); !errors.Is(err, ErrUncertainHistory) {
		t.Fatalf("uncertain compact: %v", err)
	}
	assertRefresh()
	store.enabled.Store(false)
	if draft, err := service.Rewind(ctx, id, "target"); err != nil || value(draft) != "draft" {
		t.Fatalf("retry rewind: %v, %v", draft, err)
	}
	nextEvent(t, ctx, events, "context_stats")
	rewind := nextEvent(t, ctx, events, "sync_session").Data.(rewindSyncSnapshot)
	nextEvent(t, ctx, events, "branch_targets")
	if len(rewind.Messages) != 2 || rewind.Messages[1].Text() != "reply" || rewind.Messages[1].UUID == "a" {
		t.Fatalf("rewound messages: %+v", rewind.Messages)
	}
	if _, err := service.Compact(ctx, id, ""); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, ctx, events, "compact_done")
	nextEvent(t, ctx, events, "context_stats")
	service.Unsubscribe(ctx, id, "reader")
	if r, err := service.Release(ctx, id); err != nil || !r.Released {
		t.Fatalf("release: %+v, %v", r, err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || len(cold.Messages) != 1 || cold.Messages[0].Sender != conversation.SenderCompaction ||
		cold.Messages[0].UnzipLastUUID != rewind.Messages[1].UUID ||
		!strings.HasPrefix(cold.Messages[0].Text(), "[Compact] retained") {
		t.Fatalf("cold window: %+v, %v", cold.Messages, err)
	}
	targets, err := service.Branches(ctx, id)
	if err != nil || len(targets) != 2 || targets[0].UUID != cold.Messages[0].UUID || targets[1].UUID != "current" {
		t.Fatalf("cold targets: %+v, %v", targets, err)
	}
}

func TestFailedAskPublicationReleasesWaiterAndRetryCanExpire(t *testing.T) {
	ctx := testContext(t)
	file, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	store := &faultStore{Backend: file}
	attempts := make(chan error, 2)
	service := coverageService(t, ctx, Options{File: store, Run: func(ctx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(ctx); err != nil {
			return Result{Err: err}
		}
		for _, fail := range []bool{true, false} {
			store.enabled.Store(fail)
			_, err := turn.Ask(ctx, "choice", []byte(`[]`), 0)
			attempts <- err
		}
		return Result{Text: "finished"}
	}})
	created, err := service.Create(ctx, CreateOptions{})
	if err != nil {
		t.Fatal(err)
	}
	id := created.ID
	events := serviceWatcher(t, ctx, service, id, "reader")
	if err := service.Post(ctx, id, Input{RequestID: "start", Content: "choose"}); err != nil {
		t.Fatal(err)
	}
	if err := coverageReceive(t, ctx, attempts); !errors.Is(err, ErrUncertainHistory) {
		t.Fatalf("failed ask: %v", err)
	}
	if err := coverageReceive(t, ctx, attempts); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("retry ask: %v", err)
	}
	ask := coverageEvent(t, ctx, events, "ask", "ask_settled", "error")
	settled := nextEvent(t, ctx, events, "ask_settled")
	if ask.UUID == "" || settled.UUID == "" || settled.Data.(Answer).State != "expired" {
		t.Fatalf("ask settlement: %+v, %+v", ask, settled)
	}
	coverageEvent(t, ctx, events, "done", "ask", "ask_settled", "error")
	if err := service.Post(ctx, id, Input{RequestID: "late", ToolCallID: "choice", Content: "late"}); !errors.Is(err, ErrInactiveAsk) {
		t.Fatalf("expired waiter: %v", err)
	}
	snap, err := service.Get(ctx, id)
	if err != nil || len(snap.Questions) != 0 || len(snap.Messages) != 1 {
		t.Fatalf("expired ask state: %+v, %v", snap, err)
	}
	if len(snap.Events) != 1 || !reflect.DeepEqual(snap.Events[0], settled.Wire()) {
		t.Fatalf("replayed expired question or lost settlement: %s", snap.Events)
	}
}

func TestFailedHistoryScanPublishesNeitherForkNorColdOwner(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "scan-retry"
	seedHistory(t, root, id, `{}`, `{"uuid":"u","role":"user","content":"confirmed"}`)
	before, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(root, id, "history.jsonl")
	if err := os.Rename(path, path+".saved"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(path, 0o700); err != nil {
		t.Fatal(err)
	}
	for _, target := range []string{"current", "u"} {
		branch, err := service.Fork(ctx, id, target)
		_, missing := errors.AsType[*conversation.BranchTargetNotFoundError](err)
		if err == nil || errors.Is(err, ErrNotFound) || missing || branch.Session.ID != "" {
			t.Fatalf("fork to %q lost read error: %q, %v", target, branch.Session.ID, err)
		}
	}
	if entries, err := os.ReadDir(root); err != nil || len(entries) != 1 || entries[0].Name() != id {
		t.Fatalf("unexpected child: %v, %v", entries, err)
	}
	if r, err := service.Release(ctx, id); err != nil || !r.Released {
		t.Fatalf("release: %+v, %v", r, err)
	}
	if _, err := service.Resume(ctx, id, Override{}); err == nil || errors.Is(err, ErrNotFound) {
		t.Fatalf("resume lost read error: %v", err)
	}
	if _, err := service.Branches(ctx, id); !errors.Is(err, ErrNotFound) {
		t.Fatalf("partial owner remained loaded: %v", err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(path+".saved", path); err != nil {
		t.Fatal(err)
	}
	after, err := service.Resume(ctx, id, Override{})
	if err != nil || !reflect.DeepEqual(after.Messages, before.Messages) {
		t.Fatalf("reloaded prefix: %+v, %v", after.Messages, err)
	}
	retry, err := service.Fork(ctx, id, "current")
	if err != nil || len(retry.Session.Messages) != 1 || retry.Session.Messages[0].Text() != "confirmed" {
		t.Fatalf("fork retry: %+v, %v", retry.Session.Messages, err)
	}
}
