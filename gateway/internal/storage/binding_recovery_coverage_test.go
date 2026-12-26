package storage

import (
	"bytes"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"testing"
)

func TestCoverageBindingRetrySettlesUncertainOrdinaryAppend(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	const orphan = `{"uuid":"orphan","role":"user","content":"unconfirmed ordinary append"}`
	writeFault, truncateFault := errors.New("append sync fault"), errors.New("tail truncate fault")
	syncAppendHistory := store.syncAppendHistory
	store.syncAppendHistory = func(*os.File) error { return writeFault }
	store.truncateHistory = func(*os.File, int64) error { return truncateFault }
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(orphan)}); result != Indeterminate || !errors.Is(err, writeFault) || !errors.Is(err, truncateFault) {
		t.Fatalf("ordinary append = %v, %v", result, err)
	}
	store.syncAppendHistory = syncAppendHistory
	dir := filepath.Join(store.root, bindingTestID)
	path := filepath.Join(dir, historyFile)
	uncertain, err := os.ReadFile(path)
	must(t, err)
	if !bytes.Contains(uncertain, []byte(orphan)) {
		t.Fatalf("missing physical uncertainty: %s", uncertain)
	}
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, truncateFault) {
		t.Fatalf("binding while ordinary tail cannot be rolled back = %v, %v", result, err)
	}
	requireBinding(t, store, log, []string{"Read"}, oldRecord)
	requireBindingFilesCleared(t, dir)
	retained, err := os.ReadFile(path)
	must(t, err)
	if !bytes.Equal(retained, uncertain) {
		t.Fatalf("failed binding changed the physical history: %s", retained)
	}
	store.truncateHistory = (*os.File).Truncate
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Committed || err != nil {
		t.Fatalf("binding retry after repair = %v, %v", result, err)
	}
	requireBinding(t, store, log, []string{"Write"}, oldRecord, newRecord)
	physical, err := os.ReadFile(path)
	must(t, err)
	if bytes.Contains(physical, []byte(orphan)) {
		t.Fatalf("retry retained the abandoned record: %s", physical)
	}
	if pending, err := store.RequiresRecovery(bindingTestID); err != nil || pending {
		t.Fatalf("recovery state after retry = %t, %v", pending, err)
	}
	requireBindingFilesCleared(t, dir)
}

func TestCoverageBindingDirectorySyncFailurePreservesCommitWitness(t *testing.T) {
	for _, tc := range []struct {
		name        string
		stage       bool
		intent      bool
		result      WriteResult
		recoverable bool
	}{
		{"before any witness is installed", false, false, NotCommitted, false},
		{"while only the staged metadata exists", true, false, NotCommitted, false},
		{"after the intent is written", true, true, NotCommitted, true},
		{"after metadata is published", false, true, Indeterminate, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			store := openFileStore(t)
			must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
			log, err := store.OpenLog(bindingTestID)
			must(t, err)
			appendRecord(t, log, oldRecord)
			syncFault := errors.New("binding directory sync fault")
			failed := false
			store.syncBindingDir = func(dir string) error {
				fileExists := func(name string) bool {
					_, err := os.Lstat(filepath.Join(dir, name))
					if errors.Is(err, fs.ErrNotExist) {
						return false
					}
					must(t, err)
					return true
				}
				if fileExists(bindingStageFile) == tc.stage && fileExists(bindingIntentFile) == tc.intent {
					failed = true
					return syncFault
				}
				return syncDirectory(dir)
			}
			result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord)
			if !failed || result != tc.result {
				t.Fatalf("sync phase not exercised: failed=%t, result=%v, error=%v", failed, result, err)
			}
			refs, records := []string{"Read"}, []string{oldRecord}
			if !errors.Is(err, syncFault) {
				t.Fatalf("missing sync failure: %v", err)
			}
			if !tc.stage && tc.intent {
				// A fresh owner can confirm the visible rename once sync recovers.
				refs, records = []string{"Write"}, append(records, newRecord)
			}
			log.Seal()
			fresh, err := NewFile(store.root)
			must(t, err)
			log, err = fresh.OpenLog(bindingTestID)
			must(t, err)
			requireBinding(t, fresh, log, refs, records...)
			if pending, err := fresh.RequiresRecovery(bindingTestID); err != nil || pending != tc.recoverable {
				t.Fatalf("cold recovery state = %t, %v; want %t", pending, err, tc.recoverable)
			}
			appendRecord(t, log, laterRecord)
			requireBinding(t, fresh, log, refs, append(records, laterRecord)...)
			requireBindingFilesCleared(t, filepath.Join(fresh.root, bindingTestID))
		})
	}
}

func TestCoverageInvalidBindingWitnessBlocksMutation(t *testing.T) {
	for _, tc := range []struct {
		name string
		make func(*testing.T, string)
		want error
	}{
		{"unsupported intent offset", func(t *testing.T, dir string) {
			writeAt(t, filepath.Join(dir, bindingIntentFile), []byte(`{"previous_size":-2}`))
		}, ErrInvalidRecord},
		{"oversized intent", func(t *testing.T, dir string) {
			raw := append([]byte(`{"previous_size":0}`), bytes.Repeat([]byte{' '}, 1024)...)
			writeAt(t, filepath.Join(dir, bindingIntentFile), raw)
		}, ErrInvalidRecord},
		{"intent symlink", func(t *testing.T, dir string) {
			writeAt(t, filepath.Join(dir, "unrelated.json"), []byte(`{"previous_size":0}`))
			must(t, os.Symlink("unrelated.json", filepath.Join(dir, bindingIntentFile)))
		}, ErrRecoveryRequired},
		{"metadata witness is a directory", func(t *testing.T, dir string) {
			writeAt(t, filepath.Join(dir, bindingIntentFile), []byte(`{"previous_size":0}`))
			must(t, os.Mkdir(filepath.Join(dir, bindingStageFile), 0o700))
		}, ErrInvalidRecord},
	} {
		t.Run(tc.name, func(t *testing.T) {
			store := openFileStore(t)
			must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
			log, err := store.OpenLog(bindingTestID)
			must(t, err)
			appendRecord(t, log, oldRecord)
			dir := filepath.Join(store.root, bindingTestID)
			metaPath, historyPath := filepath.Join(dir, metadataFile), filepath.Join(dir, historyFile)
			originalMeta, err := os.ReadFile(metaPath)
			must(t, err)
			originalHistory, err := os.ReadFile(historyPath)
			must(t, err)
			tc.make(t, dir)
			fresh, err := NewFile(store.root)
			must(t, err)
			log, err = fresh.OpenLog(bindingTestID)
			must(t, err)
			yielded := 0
			err = log.Scan(func(json.RawMessage) bool { yielded++; return true })
			if yielded != 0 || !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, tc.want) {
				t.Fatalf("confirmed boundary is unknown: yielded=%d, error=%v", yielded, err)
			}
			if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, tc.want) {
				t.Fatalf("invalid witness allowed write: %v, %v", result, err)
			}
			if _, err := os.Lstat(filepath.Join(dir, bindingIntentFile)); err != nil {
				t.Fatalf("failed recovery removed the intent: %v", err)
			}
			storedMeta, err := os.ReadFile(metaPath)
			must(t, err)
			storedHistory, err := os.ReadFile(historyPath)
			must(t, err)
			if !bytes.Equal(storedMeta, originalMeta) || !bytes.Equal(storedHistory, originalHistory) {
				t.Fatalf("failed recovery modified the confirmed files: metadata=%s history=%s", storedMeta, storedHistory)
			}
		})
	}
}

func TestCoverageBindingMissingConfirmedHistoryRequiresRestoration(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	dir := filepath.Join(store.root, bindingTestID)
	path := filepath.Join(dir, historyFile)
	backup := filepath.Join(dir, "retained-history")
	moved := false
	store.syncBindingDir = func(dir string) error {
		state, err := liveBindingState(dir)
		if err != nil {
			return err
		}
		if !moved && state != nil && state.staged {
			// Model loss of the previously confirmed file after its offset has
			// been recorded in the durable intent.
			if err := os.Rename(path, backup); err != nil {
				return err
			}
			moved = true
		}
		return syncDirectory(dir)
	}
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); !moved || result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("binding used an absent confirmed history: moved=%t, %v, %v", moved, result, err)
	}
	log.Seal()
	fresh, err := NewFile(store.root)
	must(t, err)
	log, err = fresh.OpenLog(bindingTestID)
	must(t, err)
	if err := log.Scan(func(json.RawMessage) bool {
		t.Fatal("emitted history with no confirmed prefix")
		return false
	}); !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("cold read allowed an absent confirmed prefix: %v", err)
	}
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) {
		t.Fatalf("cold binding retry replaced missing confirmed bytes: %v, %v", result, err)
	}
	if _, err := os.Lstat(path); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("binding recreated missing history: %v", err)
	}
	must(t, os.Rename(backup, path))
	requireBinding(t, fresh, log, []string{"Read"}, oldRecord)
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Committed || err != nil {
		t.Fatalf("binding retry after restoring history = %v, %v", result, err)
	}
	requireBinding(t, fresh, log, []string{"Write"}, oldRecord, newRecord)
	requireBindingFilesCleared(t, dir)
}

func TestCoverageBindingRollbackKeepsStageUntilIntentRemovalIsDurable(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	appendFault, cleanupFault := errors.New("partial history write"), errors.New("intent removal sync fault")
	appendAttempted := false
	store.writeHistory = func(file *os.File, data []byte) (int, error) {
		appendAttempted = true
		written, err := file.Write(data[:len(data)/2])
		return written, errors.Join(err, appendFault)
	}
	store.syncBindingDir = func(dir string) error {
		if appendAttempted {
			if _, err := os.Lstat(filepath.Join(dir, bindingIntentFile)); errors.Is(err, fs.ErrNotExist) {
				return cleanupFault
			} else if err != nil {
				return err
			}
		}
		return syncDirectory(dir)
	}
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Indeterminate || !errors.Is(err, appendFault) || !errors.Is(err, cleanupFault) {
		t.Fatalf("append and cleanup failure = %v, %v", result, err)
	}
	dir := filepath.Join(store.root, bindingTestID)
	if _, err := os.Lstat(filepath.Join(dir, bindingStageFile)); err != nil {
		t.Fatalf("removed the rollback witness before syncing intent removal: %v", err)
	}
	physical, err := os.ReadFile(filepath.Join(dir, historyFile))
	must(t, err)
	if string(physical) != oldRecord+"\n" {
		t.Fatalf("partial write survived rollback: %s", physical)
	}
	log.Seal()
	fresh, err := NewFile(store.root)
	must(t, err)
	log, err = fresh.OpenLog(bindingTestID)
	must(t, err)
	requireBinding(t, fresh, log, []string{"Read"}, oldRecord)
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Committed || err != nil {
		t.Fatalf("cold retry could not settle the remaining witness: %v, %v", result, err)
	}
	requireBinding(t, fresh, log, []string{"Write"}, oldRecord, newRecord)
	requireBindingFilesCleared(t, dir)
}
