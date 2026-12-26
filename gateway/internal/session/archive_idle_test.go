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

type archiveScanContext struct {
	context.Context
	entered chan struct{}
	resume  <-chan struct{}
	checks  int
}

func (c *archiveScanContext) Err() error {
	c.checks++
	// The first batch has been enumerated when storage checks its first entry.
	if c.checks == 4 {
		close(c.entered)
		<-c.resume
	}
	return c.Context.Err()
}

func TestArchiveIdleCanceledDuringFileScan(t *testing.T) {
	ctx := testContext(t)
	job, cancel := context.WithCancel(ctx)
	defer cancel()
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	ids := []string{"first", "second"}
	for _, id := range ids {
		if err := store.SaveMetadata(id, storage.Metadata{SessionName: ptr(id), LastInteraction: ptr("2020-01-01T00:00:00Z")}); err != nil {
			t.Fatal(err)
		}
	}
	entered := make(chan struct{})
	service := coverageService(t, ctx, Options{File: archiveSummaryStore{store, func(readCtx context.Context, selection []string) ([]storage.Summary, error) {
		if selection != nil {
			t.Errorf("archive sweep selection = %v, want nil", selection)
		}
		return store.ReadSummaries(&archiveScanContext{Context: readCtx, entered: entered, resume: job.Done()}, selection)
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
	select {
	case <-entered:
		cancel()
	case got := <-done:
		t.Fatalf("archive sweep bypassed the cancelable file scan: %+v", got)
	case <-ctx.Done():
		t.Fatal("archive sweep did not enter file scan")
	}
	if got := coverageReceive(t, ctx, done); len(got.archived) != 0 || !errors.Is(got.err, context.Canceled) {
		t.Fatalf("archive sweep canceled during file scan: %+v", got)
	}
	for _, id := range ids {
		if live, err := store.ResolveID(id); live != id || err != nil {
			t.Fatalf("canceled sweep moved %q: live ID=%q, err=%v", id, live, err)
		}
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
