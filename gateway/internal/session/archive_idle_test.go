package session

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"syscall"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type archiveSummaryStore struct {
	*storage.FileStore
	read func(context.Context, []string) ([]storage.Summary, error)
}

func (s archiveSummaryStore) ReadSummaries(ctx context.Context, ids []string) ([]storage.Summary, error) {
	return s.read(ctx, ids)
}

func TestArchiveIdlePreCanceled(t *testing.T) {
	ctx := testContext(t)
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	service := coverageService(t, ctx, Options{File: archiveSummaryStore{store, func(context.Context, []string) ([]storage.Summary, error) {
		t.Fatal("pre-canceled archive sweep read the store")
		return nil, nil
	}}})
	job, cancel := context.WithCancel(ctx)
	cancel()
	if archived, err := service.ArchiveIdle(job, time.Hour); len(archived) != 0 || !errors.Is(err, context.Canceled) {
		t.Fatalf("pre-canceled archive sweep = %v, %v", archived, err)
	}
}

func TestArchiveIdleCanceledDuringSummaryRead(t *testing.T) {
	ctx := testContext(t)
	job, cancel := context.WithCancel(ctx)
	defer cancel()
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	const id = "cold"
	if err := store.SaveMetadata(id, storage.Metadata{SessionName: ptr(id), LastInteraction: ptr("2020-01-01T00:00:00Z")}); err != nil {
		t.Fatal(err)
	}
	entered := make(chan context.Context, 1)
	reads := 0
	service := coverageService(t, ctx, Options{File: archiveSummaryStore{store, func(readCtx context.Context, selection []string) ([]storage.Summary, error) {
		reads++
		if reads == 1 {
			entered <- readCtx
		}
		if selection != nil {
			t.Errorf("archive sweep selection = %v, want nil", selection)
		}
		select {
		case <-readCtx.Done():
			return nil, readCtx.Err()
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}}})
	type result struct {
		archived []string
		err      error
	}
	done := make(chan result, 1)
	go func() {
		archived, err := service.ArchiveIdle(job, time.Hour)
		done <- result{archived, err}
	}()
	readCtx := coverageReceive(t, ctx, entered)
	if err := readCtx.Err(); err != nil {
		t.Fatalf("summary read entered with a canceled context: %v", err)
	}
	cancel()
	got := coverageReceive(t, ctx, done)
	select {
	case <-readCtx.Done():
	default:
		t.Fatal("cancellation did not reach the summary read")
	}
	if reads != 1 || len(got.archived) != 0 || !errors.Is(got.err, context.Canceled) {
		t.Fatalf("archive sweep canceled during summary read: %+v after %d reads", got, reads)
	}
	if live, err := store.ResolveID(id); live != id || err != nil {
		t.Fatalf("canceled sweep moved %q: live ID=%q, err=%v", id, live, err)
	}
}

func TestArchiveIdleCanceledAfterEmptyScan(t *testing.T) {
	ctx := testContext(t)
	job, cancel := context.WithCancel(ctx)
	defer cancel()
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	service := coverageService(t, ctx, Options{File: archiveSummaryStore{store, func(readCtx context.Context, ids []string) ([]storage.Summary, error) {
		rows, err := store.ReadSummaries(readCtx, ids)
		if err != nil || len(rows) != 0 {
			t.Fatalf("empty file scan = %v, %v", rows, err)
		}
		cancel()
		return rows, nil
	}}})
	if archived, err := service.ArchiveIdle(job, time.Hour); len(archived) != 0 || !errors.Is(err, context.Canceled) {
		t.Fatalf("cancellation at empty scan completion = %v, %v", archived, err)
	}
}

func TestArchiveIdlePreservesFileErrors(t *testing.T) {
	t.Run("root symlink loop", func(t *testing.T) {
		root := filepath.Join(t.TempDir(), "sessions")
		if err := os.Symlink(filepath.Base(root), root); err != nil {
			t.Fatal(err)
		}
		service, _ := newListService(t, root)
		if archived, err := service.ArchiveIdle(t.Context(), time.Hour); len(archived) != 0 || !errors.Is(err, syscall.ELOOP) {
			t.Fatalf("archive sweep root error = %v, %v", archived, err)
		}
		if rows, err := service.List(t.Context(), ListFilter{}); len(rows) != 0 || err != nil {
			t.Fatalf("list with an unavailable file root = %v, %v", rows, err)
		}
	})
	t.Run("invalid metadata file", func(t *testing.T) {
		root := t.TempDir()
		if err := os.MkdirAll(filepath.Join(root, "broken", "metadata.json"), 0o700); err != nil {
			t.Fatal(err)
		}
		service, _ := newListService(t, root)
		if archived, err := service.ArchiveIdle(t.Context(), time.Hour); len(archived) != 0 ||
			!errors.Is(err, storage.ErrSessionSummaryRead) || !errors.Is(err, os.ErrInvalid) {
			t.Fatalf("archive sweep metadata error = %v, %v", archived, err)
		}
		if rows, err := service.List(t.Context(), ListFilter{}); rows != nil ||
			!errors.Is(err, ErrListUnavailable) || !errors.Is(err, storage.ErrSessionSummaryRead) || !errors.Is(err, os.ErrInvalid) {
			t.Fatalf("list with an unreadable summary = %v, %v", rows, err)
		}
	})
}
