package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"image"
	"image/color"
	"image/gif"
	"reflect"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestCoverageForkKeepsPromptAndMediaAcrossRelease(t *testing.T) {
	ctx := testContext(t)
	service := coverageService(t, ctx, Options{Run: func(runCtx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(runCtx); err != nil {
			return Result{Err: err}
		}
		binding, err := turn.Execution(runCtx)
		return Result{Text: binding.System.Compose().Text(), Err: err}
	}})
	parent := "append-parent"
	const appendPrompt = "line one\n第二行"
	if _, err := service.Create(ctx, CreateOptions{ID: &parent, Override: Override{AppendSystemPrompt: ptr(appendPrompt)}}); err != nil {
		t.Fatal(err)
	}
	var body bytes.Buffer
	pixel := image.NewPaletted(image.Rect(0, 0, 1, 1), color.Palette{color.Black, color.White})
	if err := gif.Encode(&body, pixel, nil); err != nil {
		t.Fatal(err)
	}
	ref, err := service.UploadMedia(ctx, parent, "shared.gif", body.Bytes())
	if err != nil {
		t.Fatal(err)
	}
	_, events := coverageSubscription(t, ctx, service, parent, "parent-reader")
	if err := service.Post(ctx, parent, Input{RequestID: "seed", Content: "image seed", Media: []conversation.MediaRef{ref}}); err != nil {
		t.Fatal(err)
	}
	const wantPrompt = "test prompt\n\n" + appendPrompt
	if text := coverageEvent(t, ctx, events, "done", "error").Data.(Result).Text; text != wantPrompt {
		t.Fatalf("parent system prompt %q, want %q", text, wantPrompt)
	}
	if _, err := service.Fork(ctx, parent, "missing-target"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("fork with unknown target: %v", err)
	}
	branch, err := service.Fork(ctx, parent, "current")
	if err != nil {
		t.Fatal(err)
	}
	child := branch.Session.ID
	if branch.Session.Metadata.ForkedFrom == nil || *branch.Session.Metadata.ForkedFrom != parent || len(branch.Session.Messages) != 1 {
		t.Fatalf("fork snapshot: %+v", branch.Session)
	}
	if contents, err := service.ReadMedia(ctx, child, ref.ID); err != nil || !bytes.Equal(contents, body.Bytes()) {
		t.Fatalf("forked media %x, %v", contents, err)
	}
	if result, err := service.Release(ctx, child); err != nil || !result.Released {
		t.Fatalf("release child: %+v, %v", result, err)
	}
	cold, err := service.Resume(ctx, child, Override{})
	if err != nil || !reflect.DeepEqual(cold.Messages, branch.Session.Messages) {
		t.Fatalf("hydrated child history: %+v, %v", cold.Messages, err)
	}
	_, events = coverageSubscription(t, ctx, service, child, "child-reader")
	if err := service.Post(ctx, child, Input{RequestID: "followup", Content: "next"}); err != nil {
		t.Fatal(err)
	}
	if text := coverageEvent(t, ctx, events, "done", "error").Data.(Result).Text; text != wantPrompt {
		t.Fatalf("child system prompt %q", text)
	}
	unchanged, err := service.Get(ctx, parent)
	if err != nil || len(unchanged.Messages) != 1 || value(unchanged.Metadata.AppendSystemPrompt) != appendPrompt {
		t.Fatalf("parent changed by child resume: %+v, %v", unchanged, err)
	}
}

func TestCoverageTagAndArchivePolicyForColdSessions(t *testing.T) {
	ctx := testContext(t)
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	service := coverageService(t, ctx, Options{File: store, Run: func(ctx context.Context, turn *Turn) Result {
		return Result{Err: turn.CommitInput(ctx)}
	}})
	for _, id := range []string{"old-session", "pinned-session"} {
		if _, err := service.Create(ctx, CreateOptions{ID: &id, Tags: []string{"old", "old"}}); err != nil {
			t.Fatal(err)
		}
		_, events := coverageSubscription(t, ctx, service, id, "archive-observer")
		if err := service.Post(ctx, id, Input{RequestID: "first", Content: "archived history"}); err != nil {
			t.Fatal(err)
		}
		coverageEvent(t, ctx, events, "done", "error")
		if _, err := service.Archive(ctx, id, true); !errors.Is(err, ErrBusy) || !strings.Contains(err.Error(), "subscribed") {
			t.Fatalf("archive with subscriber: %v", err)
		}
		service.Unsubscribe(ctx, id, "archive-observer")
		if released, err := service.Release(ctx, id); err != nil || !released.Released {
			t.Fatalf("release: %+v, %v", released, err)
		}
		if released, err := service.Release(ctx, id); err != nil || released.Released || released.Detail != "not loaded" {
			t.Fatalf("second release: %+v, %v", released, err)
		}
		meta, err := store.LoadMetadata(id)
		if err != nil || meta == nil {
			t.Fatalf("metadata: %+v, %v", meta, err)
		}
		meta.LastInteraction = ptr("2020-01-01T00:00:00")
		if err := store.SaveMetadata(id, *meta); err != nil {
			t.Fatal(err)
		}
	}
	update, err := service.Tags(ctx, "pinned-session", []string{"pin", "pin"}, []string{"old", "missing"})
	if err != nil || !slices.Equal(update.Tags, []string{"pin"}) || !slices.Equal(update.Added, []string{"pin"}) ||
		!slices.Equal(update.Removed, []string{"old"}) || update.TagMeta["pin"].AddedAt == nil || len(update.TagMeta) != 1 {
		t.Fatalf("cold tag update: %+v, %v", update, err)
	}
	for _, tag := range []string{"", "-hide", "two words", "with,comma", strings.Repeat("中", 65), "\xff"} {
		if _, err := service.Tags(ctx, "pinned-session", []string{tag}, nil); !errors.Is(err, ErrInvalidInput) {
			t.Errorf("invalid add tag %q: %v", tag, err)
		}
	}
	if _, err := service.Tags(ctx, "pinned-session", nil, []string{"bad tag"}); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("invalid remove tag: %v", err)
	}
	rows, err := service.List(ctx, ListFilter{Statuses: []string{"inactive"}, Tags: []string{"pin"}})
	if err != nil || len(rows) != 1 || rows[0].ID != "pinned-session" || value(rows[0].Name) != "archived history" {
		t.Fatalf("pinned inactive rows: %+v, %v", rows, err)
	}
	archived, err := service.ArchiveIdle(ctx, time.Hour)
	if err != nil || !slices.Equal(archived, []string{"old-session"}) {
		t.Fatalf("auto archive: %v, %v", archived, err)
	}
	entries, err := service.ListArchived(ctx)
	if err != nil || len(entries) != 1 {
		t.Fatalf("archive entries: %+v, %v", entries, err)
	}
	if _, err := service.Resume(ctx, "old-session", Override{}); !errors.Is(err, ErrArchived) {
		t.Fatalf("archived resume: %v", err)
	}
	if result, err := service.Archive(ctx, "old-session", true); err != nil || !result.Archived || result.Changed {
		t.Fatalf("repeated archive: %+v, %v", result, err)
	}
	if result, err := service.Archive(ctx, "old-session", false); err != nil || result.Archived || !result.Changed {
		t.Fatalf("restore: %+v, %v", result, err)
	}
	if result, err := service.Archive(ctx, "old-session", false); err != nil || result.Archived || result.Changed {
		t.Fatalf("repeated restore: %+v, %v", result, err)
	}
	cold, err := service.Resume(ctx, "old-session", Override{})
	if err != nil || len(cold.Messages) != 1 || cold.Messages[0].Text() != "archived history" || !slices.Equal(cold.Metadata.Tags, []string{"old"}) {
		t.Fatalf("history after archive/restore: %+v, %v", cold, err)
	}
	if evicted := service.EvictIdle(ctx, 0); !slices.Equal(evicted, []string{"old-session"}) {
		t.Fatalf("evicted: %v", evicted)
	}
}

// Return one indeterminate write through the actual MessageLog interface. The
// storage package separately injects sync and truncate failures into its file log.
type coverageFaultStore struct {
	*storage.FileStore
	fail atomic.Bool
}

type coverageFaultLog struct {
	storage.MessageLog
	fail *atomic.Bool
}

func (s *coverageFaultStore) OpenLog(id string) (storage.MessageLog, error) {
	log, err := s.FileStore.OpenLog(id)
	if err != nil {
		return nil, err
	}
	return &coverageFaultLog{MessageLog: log, fail: &s.fail}, nil
}

func (l *coverageFaultLog) AppendBatch(records []json.RawMessage) (storage.WriteResult, error) {
	if l.fail.CompareAndSwap(true, false) {
		return storage.Indeterminate, storage.ErrRecoveryRequired
	}
	return l.MessageLog.AppendBatch(records)
}

func TestCoverageUncertainAppendRefreshesTwoSubscribersAndRehydrates(t *testing.T) {
	ctx := testContext(t)
	file, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	store := &coverageFaultStore{FileStore: file}
	service := coverageService(t, ctx, Options{File: store, Run: func(ctx context.Context, turn *Turn) Result {
		return Result{Err: turn.CommitInput(ctx)}
	}})
	id := "recovery"
	if _, err := service.Create(ctx, CreateOptions{ID: &id}); err != nil {
		t.Fatal(err)
	}
	_, first := coverageSubscription(t, ctx, service, id, "first")
	_, second := coverageSubscription(t, ctx, service, id, "second")
	if err := service.Post(ctx, id, Input{RequestID: "confirmed", Content: "confirmed prefix"}); err != nil {
		t.Fatal(err)
	}
	var confirmed conversation.Message
	for _, events := range []chan Event{first, second} {
		confirmed = coverageEvent(t, ctx, events, "user_message_committed").Data.(InputCommit).Message
		coverageEvent(t, ctx, events, "done", "error")
	}
	store.fail.Store(true)
	if err := service.Post(ctx, id, Input{RequestID: "uncertain", Content: "uncertain input"}); err != nil {
		t.Fatal(err)
	}
	for _, events := range []chan Event{first, second} {
		refresh := coverageEvent(t, ctx, events, "session_history_refreshed", "user_messages_dropped", "user_message_committed", "turn_started", "sync_session").Data.(Snapshot)
		if len(refresh.Messages) != 1 || refresh.Messages[0].UUID != confirmed.UUID || len(refresh.Pending) != 0 {
			t.Fatalf("confirmed prefix after uncertain write: %+v", refresh)
		}
	}
	service.Unsubscribe(ctx, id, "first")
	service.Unsubscribe(ctx, id, "second")
	if result, err := service.Release(ctx, id); err != nil || !result.Released {
		t.Fatalf("release after uncertain write: %+v, %v", result, err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || len(cold.Messages) != 1 || cold.Messages[0].UUID != confirmed.UUID {
		t.Fatalf("cold prefix after uncertain write: %+v, %v", cold.Messages, err)
	}
	_, resumed := coverageSubscription(t, ctx, service, id, "resumed")
	if err := service.Post(ctx, id, Input{RequestID: "recovered", Content: "new input"}); err != nil {
		t.Fatal(err)
	}
	coverageEvent(t, ctx, resumed, "done", "error")
	final, err := service.Get(ctx, id)
	if err != nil || len(final.Messages) != 2 || final.Messages[0].UUID != confirmed.UUID || final.Messages[1].Text() != "new input" {
		t.Fatalf("recovered history: %+v, %v", final.Messages, err)
	}
}
