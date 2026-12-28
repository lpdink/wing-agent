package storage

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"syscall"
	"testing"
	"time"
)

func TestForkRejectsDamagedPrefixAndRetriesAfterHistorySyncFailure(t *testing.T) {
	store := openFileStore(t)
	var batches int
	store.ObserveAppend(func(time.Duration, int64) { batches++ })
	broken := forkFixture()
	broken.Records = append(broken.Records, json.RawMessage(`{"content":"\ud800"}`))
	type stager interface {
		StageFork(context.Context, ForkContent) (ForkStage, error)
	}
	for _, backend := range []stager{store, NewMemory()} {
		if stage, err := backend.StageFork(t.Context(), broken); stage != nil || !errors.Is(err, ErrInvalidRecord) {
			t.Fatalf("%T staged partial batch: %v, %v", backend, stage, err)
		}
	}
	store.syncHistory = func(*os.File) error { return syscall.ENOSPC }
	if stage, err := store.StageFork(t.Context(), forkFixture()); stage != nil || !errors.Is(err, syscall.ENOSPC) {
		t.Fatalf("stage on failed sync: %v, %v", stage, err)
	}
	if entries, err := os.ReadDir(store.root); err != nil || len(entries) != 0 {
		t.Fatalf("uncommitted fork remains: %v, %v", entries, err)
	}
	store.syncHistory = (*os.File).Sync
	stage, err := store.StageFork(t.Context(), forkFixture())
	must(t, err)
	defer stage.Discard()
	if batches != 0 {
		t.Fatalf("observed %d unpublished forks", batches)
	}
	_, err = stage.Publish(t.Context(), "retry")
	must(t, err)
	assertCompleteFileFork(t, store, "retry")
	if batches != 1 {
		t.Fatalf("observed %d published forks", batches)
	}
}

func TestForkCannotPublishWhileArchiveRootIsUnresolvable(t *testing.T) {
	store := openFileStore(t)
	const id = "branch"
	writeAt(t, pathIn(pathIn(store.root, id), historyFile), []byte(oldRecord+"\n"))
	must(t, store.Archive(id, time.Now()))
	stage, err := store.StageFork(t.Context(), forkFixture())
	must(t, err)
	defer stage.Discard()
	saved := store.root + ".saved"
	must(t, os.Rename(store.root, saved))
	writeAt(t, store.root, []byte("occupied"))
	if next, err := store.StageFork(t.Context(), forkFixture()); next != nil || !errors.Is(err, syscall.ENOTDIR) {
		t.Fatalf("new stage under occupied root: %v, %v", next, err)
	}
	if log, err := stage.Publish(t.Context(), id); log != nil || !errors.Is(err, syscall.ENOTDIR) {
		t.Fatalf("published with unknown archive: %v, %v", log, err)
	}
	if rows, err := store.ListArchived(); rows != nil || !errors.Is(err, syscall.ENOTDIR) {
		t.Fatalf("archive looked empty: %+v, %v", rows, err)
	}
	if err := store.Unarchive(id); !errors.Is(err, syscall.ENOTDIR) {
		t.Fatalf("restore with unknown archive: %v", err)
	}
	assertHistoryBytes(t, store.root, []byte("occupied"))
	must(t, os.Remove(store.root))
	must(t, os.Rename(saved, store.root))
	if _, err := stage.Publish(t.Context(), id); !errors.Is(err, os.ErrExist) {
		t.Fatalf("archive collision: %v", err)
	}
	assertForkAbsent(t, store, id)
	_, err = stage.Publish(t.Context(), "other")
	must(t, err)
	assertCompleteFileFork(t, store, "other")
	must(t, store.Unarchive(id))
	assertHistoryBytes(t, pathIn(pathIn(store.root, id), historyFile), []byte(oldRecord+"\n"))
}
