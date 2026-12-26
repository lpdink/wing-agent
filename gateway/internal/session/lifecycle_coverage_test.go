package session

import (
	"context"
	"errors"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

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
