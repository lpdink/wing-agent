package storage

import (
	"bytes"
	"context"
	"errors"
	"os"
	"sync"
	"testing"
	"time"
)

func pauseArchiveRead(t *testing.T, store *FileStore, id, witness string) func() (int64, error) {
	t.Helper()
	return pauseCompression(t, witness, func(ctx context.Context) (int64, error) {
		return store.compressArchive(ctx, pathIn(store.root, archiveDir), id)
	})
}

// Pause when the compressor starts reading its open files outside the archive lock.
func pauseCompression(t *testing.T, witness string, run func(context.Context) (int64, error)) func() (int64, error) {
	t.Helper()
	deadline, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	ctx := pausedCompression{deadline, witness, make(chan struct{}), make(chan struct{})}
	done := make(chan struct{})
	var n int64
	var err error
	go func() {
		defer close(done)
		n, err = run(ctx)
	}()
	t.Cleanup(func() {
		cancel()
		select {
		case <-done:
		case <-time.After(5 * time.Second):
			t.Error("compression did not stop")
		}
	})
	select {
	case <-ctx.pause:
	case <-done:
		t.Fatalf("compression returned before reading: %d, %v", n, err)
	case <-deadline.Done():
		t.Fatal(deadline.Err())
	}
	return func() (int64, error) {
		close(ctx.resume)
		select {
		case <-done:
			return n, err
		case <-deadline.Done():
			return 0, deadline.Err()
		}
	}
}

func TestOnlyLatestCompressorCanPublishOrDiscardItsStage(t *testing.T) {
	store := openFileStore(t)
	const id = "overlap"
	root := pathIn(store.root, archiveDir)
	dir := pathIn(root, id)
	stage := archiveStage(root, id)
	plain := bytes.Repeat([]byte(oldRecord+"\n"), archiveMinBytes/len(oldRecord)+1)
	writeAt(t, pathIn(dir, historyFile), plain)
	first := pauseArchiveRead(t, store, id, stage)
	second := pauseArchiveRead(t, store, id, stage)
	if n, err := first(); err != nil || n != 0 {
		t.Fatalf("older job published: %d, %v", n, err)
	}
	assertHistoryBytes(t, pathIn(dir, historyFile), plain)
	assertAbsent(t, pathIn(dir, historyGzip))
	if n, err := second(); err != nil || n != int64(len(plain)) {
		t.Fatalf("replacement lost its stage: %d, %v", n, err)
	}
	assertAbsent(t, stage)
	assertAbsent(t, pathIn(dir, historyFile))
	must(t, store.Unarchive(id))
	assertHistoryBytes(t, pathIn(pathIn(store.root, id), historyFile), plain)
}

func TestCompressionRefusesHistoryGrowthAndRetriesFromNewSize(t *testing.T) {
	store := openFileStore(t)
	const id = "growing"
	root := pathIn(store.root, archiveDir)
	dir := pathIn(root, id)
	stage := archiveStage(root, id)
	plain := bytes.Repeat([]byte(oldRecord+"\n"), archiveMinBytes/len(oldRecord)+1)
	writeAt(t, pathIn(dir, historyFile), plain)
	resume := pauseCompression(t, stage, func(ctx context.Context) (int64, error) {
		count, err := store.CompressArchived(ctx, 1)
		return int64(count), err
	})
	file, err := os.OpenFile(pathIn(dir, historyFile), os.O_WRONLY|os.O_APPEND, 0)
	must(t, err)
	_, err = file.WriteString(laterRecord + "\n")
	must(t, errors.Join(err, file.Close()))
	updated := append(plain, []byte(laterRecord+"\n")...)
	if n, err := resume(); n != 0 || err != nil {
		t.Fatalf("changed source published: %d, %v", n, err)
	}
	assertAbsent(t, stage)
	assertAbsent(t, pathIn(dir, historyGzip))
	assertHistoryBytes(t, pathIn(dir, historyFile), updated)
	if n, err := store.CompressArchived(t.Context(), 1); err != nil || n != 1 {
		t.Fatalf("compression retry: %d, %v", n, err)
	}
	assertAbsent(t, stage)
	assertAbsent(t, pathIn(dir, historyFile))
	must(t, store.Unarchive(id))
	assertHistoryBytes(t, pathIn(pathIn(store.root, id), historyFile), updated)
}

func TestPairHealingCannotRemovePlainFromReplacementArchive(t *testing.T) {
	store := openFileStore(t)
	const id = "reused"
	root := pathIn(store.root, archiveDir)
	dir := pathIn(root, id)
	plain, packed := pathIn(dir, historyFile), pathIn(dir, historyGzip)
	old := []byte(oldRecord + "\n")
	writeAt(t, plain, old)
	writeAt(t, packed, packedBytes(t, old))
	rows, err := store.ListArchived()
	must(t, err)
	if len(rows) != 1 || rows[0].Name == nil || *rows[0].Name != "confirmed" {
		t.Fatalf("old index: %+v", rows)
	}
	resume := pauseArchiveRead(t, store, id, packed)
	must(t, os.Rename(dir, pathIn(root, ".saved")))
	replacement := []byte(laterRecord + "\n")
	writeAt(t, plain, replacement)
	writeAt(t, packed, packedBytes(t, old))
	if n, err := resume(); n != 0 || err != nil {
		t.Fatalf("healing: %d, %v", n, err)
	}
	assertHistoryBytes(t, plain, replacement)
	fresh, err := NewFile(store.root)
	must(t, err)
	rows, err = fresh.ListArchived()
	must(t, err)
	if len(rows) != 1 || rows[0].ID != id || rows[0].Name == nil || *rows[0].Name != "later" {
		t.Fatalf("stale archive title: %+v", rows)
	}
	must(t, fresh.Unarchive(id))
	assertHistoryBytes(t, pathIn(pathIn(store.root, id), historyFile), replacement)
	assertAbsent(t, pathIn(pathIn(store.root, id), historyGzip))
}

// Test defers release locks and cancel work before cleanup waits. Register after TempDir
// so the worker finishes using the store before its directory is removed.
func waitForPublicationOnCleanup(t *testing.T, done <-chan struct{}) {
	t.Helper()
	t.Cleanup(func() {
		select {
		case <-done:
		case <-time.After(5 * time.Second):
			t.Error("storage worker did not stop after unlock")
		}
	})
}

func TestRestoreRechecksLiveClaimAfterUnpacking(t *testing.T) {
	store := openFileStore(t)
	const id = "claimed"
	dir := pathIn(pathIn(store.root, archiveDir), id)
	live := pathIn(store.root, id)
	data := []byte(oldRecord + "\n")
	packed := pathIn(dir, historyGzip)
	writeAt(t, packed, packedBytes(t, data))
	// Hold the move until the verified plain copy has replaced the gzip.
	store.layout.Lock()
	unlock := sync.OnceFunc(store.layout.Unlock)
	defer unlock()
	done := make(chan struct{})
	var restoreErr error
	go func() {
		defer close(done)
		restoreErr = store.Unarchive(id)
	}()
	waitForPublicationOnCleanup(t, done)
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	ticker := time.NewTicker(time.Millisecond)
	defer ticker.Stop()
	for {
		if _, err := os.Lstat(packed); errors.Is(err, os.ErrNotExist) {
			break
		}
		select {
		case <-done:
			t.Fatalf("restore finished before claim: %v", restoreErr)
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		case <-ticker.C:
		}
	}
	must(t, os.Mkdir(live, 0o700))
	unlock()
	select {
	case <-done:
		if !errors.Is(restoreErr, ErrArchiveConflict) {
			t.Fatalf("late claim: %v", restoreErr)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	assertHistoryBytes(t, pathIn(dir, historyFile), data)
	must(t, os.Remove(live))
	fresh, err := NewFile(store.root)
	must(t, err)
	must(t, fresh.Unarchive(id))
	assertHistoryBytes(t, pathIn(live, historyFile), data)
	assertAbsent(t, dir)
}
