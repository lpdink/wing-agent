package storage

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"testing"
	"time"
)

func TestCompressionRetryAfterBlockedStageAndCancellation(t *testing.T) {
	store := openFileStore(t)
	root := pathIn(store.root, archiveDir)
	const id = "interrupted"
	dir := pathIn(root, id)
	stage := archiveStage(root, id)
	plain := bytes.Repeat([]byte(oldRecord+"\n"), archiveMinBytes/len(oldRecord)+1)
	writeAt(t, pathIn(dir, historyFile), plain)
	writeAt(t, pathIn(stage, "unrelated"), []byte("keep"))
	if n, err := store.CompressArchived(t.Context(), 1); err != nil || n != 0 {
		t.Fatalf("blocked compression: %d, %v", n, err)
	}
	assertHistoryBytes(t, pathIn(stage, "unrelated"), []byte("keep"))
	assertHistoryBytes(t, pathIn(dir, historyFile), plain)
	assertAbsent(t, pathIn(dir, historyGzip))
	must(t, os.RemoveAll(stage))

	deadline, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	ctx := pausedCompression{deadline, stage, make(chan struct{}), make(chan struct{})}
	done := make(chan error, 1)
	go func() {
		_, err := store.CompressArchived(ctx, 1)
		done <- err
	}()
	select {
	case <-ctx.pause:
		cancel()
	case <-deadline.Done():
		t.Fatal("compression did not stage the history")
	}
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("interrupted compression: %v", err)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("compression did not exit after cancellation")
	}
	assertAbsent(t, stage)
	assertAbsent(t, pathIn(dir, historyGzip))
	assertHistoryBytes(t, pathIn(dir, historyFile), plain)
	if n, err := store.CompressArchived(t.Context(), 1); err != nil || n != 1 {
		t.Fatalf("retry: %d, %v", n, err)
	}
	must(t, store.Unarchive(id))
	assertHistoryBytes(t, pathIn(pathIn(store.root, id), historyFile), plain)
}

func TestCorruptCompressedImportCannotBeReplacedByNewWrites(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	dir := pathIn(store.root, bindingTestID)
	packed := pathIn(dir, historyGzip)
	good := packedBytes(t, []byte(oldRecord+"\n"))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	for _, bad := range [][]byte{good[:3], good[:len(good)-4]} {
		writeAt(t, packed, bad)
		rows, err := store.ReadSummaries(t.Context(), nil)
		must(t, err)
		if len(rows) != 1 || rows[0].ID != bindingTestID || rows[0].FirstUserMessage != nil {
			t.Fatalf("unverified title: %+v", rows)
		}
		if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(newRecord)}); result != NotCommitted || !errors.Is(err, ErrArchiveCorrupt) {
			t.Fatalf("append over damaged import: %v, %v", result, err)
		}
		if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != NotCommitted || !errors.Is(err, ErrArchiveCorrupt) {
			t.Fatalf("binding over damaged import: %v, %v", result, err)
		}
		assertHistoryBytes(t, packed, bad)
		assertAbsent(t, pathIn(dir, historyFile))
		requireBindingFilesCleared(t, dir)
	}
	writeAt(t, packed, good)
	requireBinding(t, store, log, []string{"Read"}, oldRecord)
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Committed || err != nil {
		t.Fatalf("binding after repair: %v, %v", result, err)
	}
	requireBinding(t, store, log, []string{"Write"}, oldRecord, newRecord)
	assertAbsent(t, packed)
}

func TestArchiveMoveSurvivesUnrelatedIndexScanFailure(t *testing.T) {
	store := openFileStore(t)
	root := pathIn(store.root, archiveDir)
	index := pathIn(root, archiveIndex)
	for _, id := range []string{"frozen", "moving"} {
		writeAt(t, pathIn(pathIn(store.root, id), historyFile), []byte(oldRecord+"\n"))
	}
	must(t, store.Archive("frozen", time.Now()))
	original, err := os.ReadFile(index)
	must(t, err)
	// A damaged, unindexed neighbor makes the scan incomplete. Never publish a partial index.
	broken := pathIn(root, "neighbor")
	writeAt(t, pathIn(broken, historyFile), []byte(laterRecord+"\n"))
	witness := pathIn(broken, appendIntentFile)
	must(t, os.Mkdir(witness, 0o700))
	results := store.ArchiveBatch([]string{"missing", "moving"}, time.Now())
	if len(results) != 2 || !errors.Is(results[0], fs.ErrNotExist) || results[1] != nil {
		t.Fatalf("independent moves: %v", results)
	}
	assertAbsent(t, pathIn(store.root, "moving"))
	assertHistoryBytes(t, index, original)
	if rows, err := store.ListArchived(); !errors.Is(err, ErrInvalidRecord) || len(rows) != 0 {
		t.Fatalf("incomplete scan returned %+v, %v", rows, err)
	}
	must(t, store.Unarchive("moving"))
	assertHistoryBytes(t, pathIn(pathIn(store.root, "moving"), historyFile), []byte(oldRecord+"\n"))
	assertHistoryBytes(t, index, original)
	must(t, os.Remove(witness))
	fresh, err := NewFile(store.root)
	must(t, err)
	rows, err := fresh.ListArchived()
	must(t, err)
	if len(rows) != 2 || rows[0].ID != "frozen" || rows[0].ArchivedAt == nil || rows[1].ID != "neighbor" || rows[1].ArchivedAt != nil || rows[1].Name == nil || *rows[1].Name != "later" {
		t.Fatalf("reconciled archive: %+v", rows)
	}
}

func TestNonRegularHistoryBlocksRestoreWithoutConsumingArchive(t *testing.T) {
	for _, name := range []string{historyFile, historyGzip} {
		t.Run(name, func(t *testing.T) {
			store := openFileStore(t)
			root := pathIn(store.root, archiveDir)
			const id = "obstructed"
			dir := pathIn(root, id)
			plain := []byte(oldRecord + "\n")
			packed := packedBytes(t, plain)
			blocker := pathIn(dir, name)
			writeAt(t, pathIn(blocker, "existing"), []byte("keep"))
			if name == historyFile {
				writeAt(t, pathIn(dir, historyGzip), packed)
			}
			if err := store.Unarchive(id); err == nil || errors.Is(err, ErrArchiveCorrupt) {
				t.Fatalf("expected storage obstruction, got %v", err)
			}
			assertAbsent(t, pathIn(store.root, id))
			assertHistoryBytes(t, pathIn(blocker, "existing"), []byte("keep"))
			must(t, os.Rename(blocker, pathIn(root, ".saved-"+name)))
			if name == historyGzip {
				writeAt(t, pathIn(dir, historyGzip), packed)
			}
			must(t, store.Unarchive(id))
			assertHistoryBytes(t, pathIn(pathIn(store.root, id), historyFile), plain)
		})
	}
}
