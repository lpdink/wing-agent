package storage

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

const (
	bindingTestID = "binding"
	oldRecord     = `{"uuid":"old","role":"user","content":"confirmed"}`
	newRecord     = `{"uuid":"next","parent_uuid":"old","role":"user","content":"tool change"}`
	laterRecord   = `{"uuid":"later","role":"user","content":"later"}`
)

func splitHistory(data []byte) []string {
	return strings.Split(strings.TrimSuffix(string(data), "\n"), "\n")
}

func bindingMetadata(refs ...string) Metadata { return Metadata{Tools: &refs} }

func commitTestBinding(log MessageLog, meta Metadata, record string) (WriteResult, error) {
	return log.(interface {
		CommitBinding(Metadata, []json.RawMessage) (WriteResult, error)
	}).CommitBinding(meta, []json.RawMessage{json.RawMessage(record)})
}

func requireBinding(t *testing.T, store testStore, log MessageLog, refs []string, records ...string) {
	t.Helper()
	meta, err := store.LoadMetadata(bindingTestID)
	must(t, err)
	if meta == nil || meta.Tools == nil || !slices.Equal(*meta.Tools, refs) {
		t.Fatalf("metadata = %+v, want tools %v", meta, refs)
	}
	if rows := readRecords(t, log); !slices.Equal(rows, records) {
		t.Fatalf("history = %v, want %v", rows, records)
	}
}

func requireBindingFilesCleared(t *testing.T, dir string) {
	t.Helper()
	for _, name := range []string{bindingIntentFile, bindingStageFile} {
		if _, err := os.Lstat(filepath.Join(dir, name)); !errors.Is(err, fs.ErrNotExist) {
			t.Fatalf("private file %s remains: %v", name, err)
		}
	}
}

func TestFileBindingCrashRecovery(t *testing.T) {
	for _, phase := range []string{"before-append", "after-append", "after-publish", "after-identical-publish", "first-history"} {
		t.Run(phase, func(t *testing.T) {
			store := openFileStore(t)
			must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
			log, err := store.OpenLog(bindingTestID)
			must(t, err)
			var expected []string
			if phase != "first-history" {
				appendRecord(t, log, oldRecord)
				expected = append(expected, oldRecord)
			}
			log.Seal()
			child := exec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestFileBindingCrashWorker$")
			child.Env = append(os.Environ(), "WING_BINDING_TEST_ROOT="+store.root, "WING_BINDING_TEST_PHASE="+phase)
			output, err := child.CombinedOutput()
			var exit *exec.ExitError
			if !errors.As(err, &exit) || exit.ExitCode() != 79 {
				t.Fatalf("worker did not exit at %s: %v\n%s", phase, err, output)
			}
			dir := filepath.Join(store.root, bindingTestID)
			state, err := liveBindingState(dir)
			must(t, err)
			committed := phase == "after-publish" || phase == "after-identical-publish"
			if state == nil || state.staged == committed {
				t.Fatalf("commit witness after crash: %+v", state)
			}
			data, err := os.ReadFile(filepath.Join(dir, historyFile))
			must(t, err)
			if slices.Contains([]string{"after-append", "after-publish", "after-identical-publish", "first-history"}, phase) && !slices.Contains(splitHistory(data), newRecord) {
				t.Fatalf("child did not physically write the prospective record: %s", data)
			}
			fresh, err := NewFile(store.root)
			must(t, err)
			log, err = fresh.OpenLog(bindingTestID)
			must(t, err)
			refs := []string{"Read"}
			if phase == "after-publish" {
				refs = append(refs, "Write")
			}
			if committed {
				expected = append(expected, newRecord)
			}
			requireBinding(t, fresh, log, refs, expected...)
			if pending, err := fresh.RequiresRecovery(bindingTestID); err != nil || pending == committed {
				t.Fatalf("recovery marker after crash: %v, %v", pending, err)
			}
			if phase == "first-history" {
				if listed, err := fresh.IsListedSession(bindingTestID); err != nil || listed {
					t.Fatalf("failed first history became listed: %v, %v", listed, err)
				}
				if rows, err := fresh.ListSummaries(); err != nil || len(rows) != 0 {
					t.Fatalf("failed first history appeared in summaries: %+v, %v", rows, err)
				}
			}
			// A metadata-only write must settle the intent before replacing the
			// commit witness. A subsequent append must preserve the same choice.
			must(t, fresh.SaveMetadata(bindingTestID, bindingMetadata(refs...)))
			appendRecord(t, log, laterRecord)
			requireBinding(t, fresh, log, refs, append(expected, laterRecord)...)
			requireBindingFilesCleared(t, dir)
		})
	}
}

func TestFileBindingCrashWorker(t *testing.T) {
	root := os.Getenv("WING_BINDING_TEST_ROOT")
	if root == "" {
		return
	}
	store, err := NewFile(root)
	must(t, err)
	phase := os.Getenv("WING_BINDING_TEST_PHASE")
	refs := []string{"Read", "Write"}
	switch phase {
	case "before-append":
		store.writeHistory = func(*os.File, []byte) (int, error) { os.Exit(79); return 0, nil }
	case "after-append", "first-history":
		store.syncHistory = func(file *os.File) error {
			must(t, file.Sync())
			os.Exit(79)
			return nil
		}
	case "after-publish", "after-identical-publish":
		if phase == "after-identical-publish" {
			refs = []string{"Read"}
		}
		store.syncBindingDir = func(dir string) error {
			state, err := liveBindingState(dir)
			must(t, err)
			if state != nil && !state.staged {
				os.Exit(79)
			}
			return syncDirectory(dir)
		}
	default:
		t.Fatalf("unknown phase %q", phase)
	}
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	result, err := commitTestBinding(log, bindingMetadata(refs...), newRecord)
	t.Fatalf("commit returned before failpoint: %v, %v", result, err)
}

func TestFileBindingColdReadSurvivesRollbackFailure(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	syncFailure, rollbackFailure := errors.New("history fsync failed"), errors.New("history rollback failed")
	store.syncHistory = func(*os.File) error { return syncFailure }
	store.truncateHistory = func(*os.File, int64) error { return rollbackFailure }
	result, err := commitTestBinding(log, bindingMetadata("Read", "Write"), newRecord)
	if result != Indeterminate || !errors.Is(err, syncFailure) || !errors.Is(err, rollbackFailure) {
		t.Fatalf("double failure: %v, %v", result, err)
	}
	requireBinding(t, store, log, []string{"Read"}, oldRecord)
	dir := filepath.Join(store.root, bindingTestID)
	physical, err := os.ReadFile(filepath.Join(dir, historyFile))
	must(t, err)
	if !slices.Equal(splitHistory(physical), []string{oldRecord, newRecord}) {
		t.Fatalf("no unconfirmed tail on disk: %s", physical)
	}

	fresh, err := NewFile(store.root)
	must(t, err)
	fresh.truncateHistory = store.truncateHistory
	log, err = fresh.OpenLog(bindingTestID)
	must(t, err)
	requireBinding(t, fresh, log, []string{"Read"}, oldRecord)
	if err := fresh.Archive(bindingTestID, time.Now()); !errors.Is(err, ErrRecoveryRequired) {
		t.Fatalf("archive with an unresolved tail: %v", err)
	}
	if err := fresh.SaveMetadata(bindingTestID, bindingMetadata("Write")); !errors.Is(err, rollbackFailure) {
		t.Fatalf("metadata write bypassed recovery: %v", err)
	}
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(laterRecord)}); result != Indeterminate || !errors.Is(err, rollbackFailure) {
		t.Fatalf("history write bypassed recovery: %v, %v", result, err)
	}
	if result, err := commitTestBinding(log, bindingMetadata("Write"), laterRecord); result != Indeterminate || !errors.Is(err, rollbackFailure) {
		t.Fatalf("binding retry bypassed recovery: %v, %v", result, err)
	}
	requireBinding(t, fresh, log, []string{"Read"}, oldRecord)
	fresh.truncateHistory = (*os.File).Truncate
	appendRecord(t, log, laterRecord)
	requireBinding(t, fresh, log, []string{"Read"}, oldRecord, laterRecord)
	requireBindingFilesCleared(t, dir)
}

func TestFileBindingMetadataPublishFailure(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	dir := filepath.Join(store.root, bindingTestID)
	path := filepath.Join(dir, metadataFile)
	saved := path + ".saved"
	store.syncHistory = func(file *os.File) error {
		must(t, file.Sync())
		store.syncHistory = (*os.File).Sync
		must(t, os.Rename(path, saved))
		must(t, os.Mkdir(path, 0o700))
		return nil
	}
	result, commitErr := commitTestBinding(log, bindingMetadata("Write"), newRecord)
	must(t, os.Remove(path))
	must(t, os.Rename(saved, path))
	if result != NotCommitted || commitErr == nil {
		t.Fatalf("metadata failure: %v, %v", result, commitErr)
	}
	requireBinding(t, store, log, []string{"Read"}, oldRecord)
	requireBindingFilesCleared(t, dir)
	result, err = commitTestBinding(log, bindingMetadata("Write"), newRecord)
	if result != Committed || err != nil {
		t.Fatalf("retry: %v, %v", result, err)
	}
	requireBinding(t, store, log, []string{"Write"}, oldRecord, newRecord)
}

func TestMemoryBindingCommit(t *testing.T) {
	store := NewMemory()
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	if result, err := commitTestBinding(log, bindingMetadata("Write"), `false`); result != NotCommitted || !errors.Is(err, ErrInvalidRecord) {
		t.Fatalf("invalid record: %v, %v", result, err)
	}
	requireBinding(t, store, log, []string{"Read"}, oldRecord)
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Committed || err != nil {
		t.Fatalf("commit: %v, %v", result, err)
	}
	log.Seal()
	if result, err := commitTestBinding(log, bindingMetadata(), laterRecord); result != NotCommitted || !errors.Is(err, ErrSealed) {
		t.Fatalf("sealed commit: %v, %v", result, err)
	}
	requireBinding(t, store, log, []string{"Write"}, oldRecord, newRecord)
}
