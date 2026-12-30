package session

import (
	"compress/gzip"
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

func TestColdPendingAppliedOutsideWindowIsDiscarded(t *testing.T) {
	ctx := testContext(t)
	service, store, root := fileService(t, ctx, Options{})
	const id = "pending-outside-window"
	pending := conversation.PendingCompact{StartUUID: "summary", EndUUID: "question", CompactContent: "[Compact] already", Timestamp: "old"}
	seedHistory(t, root, id, `{}`,
		`{"role":"user","uuid":"old","content":"old"}`,
		`{"role":"event","uuid":"result","parent_uuid":"old","type":"turn_result","subtype":"interrupted","ts":"2026-01-01T12:00:00"}`,
		`{"role":"user","uuid":"`+pending.NodeID()+`","sender":"compaction","unzip_last_uuid":"result","content":"first"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"`+pending.NodeID()+`","content":"second"}`,
		`{"role":"user","uuid":"question","parent_uuid":"summary","content":"next"}`)
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	raw, err := conversation.EncodePendingCompact(pending)
	if err != nil {
		t.Fatal(err)
	}
	if err := log.WriteAux(conversation.PendingCompactKey, raw); err != nil {
		t.Fatal(err)
	}
	log.Seal()
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil || len(snap.Messages) != 2 || snap.Messages[0].UUID != "summary" || snap.Messages[1].UUID != "question" {
		t.Fatalf("cold window: %+v, %v", snap.Messages, err)
	}
	if value(snap.Metadata.LastTurnSubtype) != "interrupted" {
		t.Fatalf("cold turn metadata: %+v", snap.Metadata)
	}
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	reader, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Seal()
	if aux, err := reader.ReadAux(conversation.PendingCompactKey); err != nil || len(aux) != 0 {
		t.Fatalf("applied pending candidate survived: %s, %v", aux, err)
	}
}

func TestGzipColdRestoreMatchesPlainActiveWindow(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	rows := []string{
		`{"role":"user","uuid":"old","content":"` + strings.Repeat("old-body-", 1<<14) + `"}`,
		`{"role":"event","uuid":"result","parent_uuid":"old","type":"turn_result","subtype":"interrupted","ts":"2026-01-01T12:00:00"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"result","content":"[Compact] summary"}`,
		`{"role":"user","uuid":"active","parent_uuid":"summary","content":"next"}`,
	}
	data := []byte(strings.Join(rows, "\n") + "\n")
	seed := func(id string, packed bool) {
		dir := filepath.Join(root, id)
		if err := os.MkdirAll(dir, 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "metadata.json"), []byte(`{}`), 0o600); err != nil {
			t.Fatal(err)
		}
		if !packed {
			if err := os.WriteFile(filepath.Join(dir, "history.jsonl"), data, 0o600); err != nil {
				t.Fatal(err)
			}
			return
		}
		file, err := os.Create(filepath.Join(dir, "history.jsonl.gz"))
		if err != nil {
			t.Fatal(err)
		}
		writer := gzip.NewWriter(file)
		if _, err := writer.Write(data); err != nil {
			t.Fatal(err)
		}
		if err := writer.Close(); err != nil {
			t.Fatal(err)
		}
		if err := file.Close(); err != nil {
			t.Fatal(err)
		}
	}
	seed("plain-window", false)
	seed("gzip-window", true)
	plain, err := service.Resume(ctx, "plain-window", Override{})
	if err != nil {
		t.Fatal(err)
	}
	packed, err := service.Resume(ctx, "gzip-window", Override{})
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(plain.Messages, packed.Messages) || len(packed.Messages) != 2 ||
		packed.Messages[0].UUID != "summary" || packed.Messages[1].UUID != "active" {
		t.Fatalf("gzip window %+v differs from plain %+v", packed.Messages, plain.Messages)
	}
	for _, snap := range []Snapshot{plain, packed} {
		if value(snap.Metadata.LastTurnSubtype) != "interrupted" || value(snap.Metadata.LastTurnEnd) != "2026-01-01T12:00:00" {
			t.Fatalf("cold metadata: %+v", snap.Metadata)
		}
	}
	owner, err := service.hot("gzip-window")
	if err != nil {
		t.Fatal(err)
	}
	if err := change(ctx, owner, func(st *state) error {
		if _, ok := st.chain.Find("old"); ok {
			t.Fatal("gzip restore retained pre-compaction body")
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
}

func TestColdTurnMetadataSkipsUnreachableTrailingResult(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "summary-reachability"
	seedHistory(t, root, id, `{}`,
		`{"role":"user","uuid":"u1","content":"first"}`,
		`{"role":"event","uuid":"r1","parent_uuid":"u1","type":"turn_result","subtype":"error_during_execution","ts":"2026-01-01T12:00:00"}`,
		`{"role":"event","uuid":"done1","parent_uuid":"r1","type":"done"}`,
		`{"role":"user","uuid":"u2","parent_uuid":"done1","content":"second"}`,
		`{"role":"assistant","uuid":"a2","parent_uuid":"u2","content_blocks":[{"type":"text","text":"reply"}]}`,
		`{"role":"event","uuid":"r2","parent_uuid":"a2","type":"turn_result","subtype":"success","ts":"2026-01-02T12:00:00"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"a2","content":"[Compact] summary"}`)
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil || len(snap.Messages) != 1 || snap.Messages[0].UUID != "summary" {
		t.Fatalf("active window: %+v, %v", snap.Messages, err)
	}
	if value(snap.Metadata.LastTurnSubtype) != "error_during_execution" || value(snap.Metadata.LastTurnEnd) != "2026-01-01T12:00:00" {
		t.Fatalf("used unreachable physical result: %+v", snap.Metadata)
	}
}
