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
			original := bindingMetadata("Read")
			must(t, original.StageTools(log, json.RawMessage(`{"selected":["Read"]}`)))
			must(t, store.SaveMetadata(bindingTestID, original))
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
			recovered, err := fresh.LoadMetadata(bindingTestID)
			must(t, err)
			data, err = recovered.ReadTools(log)
			must(t, err)
			want, _ := json.Marshal(map[string][]string{"selected": refs})
			if string(data) != string(want) {
				t.Fatalf("snapshot after %s: %s, want %s", phase, data, want)
			}
			if pending, err := fresh.RequiresRecovery(bindingTestID); err != nil || pending == committed {
				t.Fatalf("recovery marker after crash: %v, %v", pending, err)
			}
			if phase == "first-history" {
				if listed, err := fresh.IsListedSession(bindingTestID); err != nil || listed {
					t.Fatalf("failed first history became listed: %v, %v", listed, err)
				}
				if rows, err := fresh.ReadSummaries(t.Context(), nil); err != nil || len(rows) != 0 {
					t.Fatalf("failed first history appeared in summaries: %+v, %v", rows, err)
				}
			}
			// A metadata-only write must settle the intent before replacing the
			// commit witness. A subsequent append must preserve the same choice.
			must(t, fresh.SaveMetadata(bindingTestID, *recovered))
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
	meta, err := store.LoadMetadata(bindingTestID)
	must(t, err)
	if phase != "after-identical-publish" {
		meta.Tools = &refs
		must(t, meta.StageTools(log, json.RawMessage(`{"selected":["Read","Write"]}`)))
	}
	result, err := commitTestBinding(log, *meta, newRecord)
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

func TestFileBindingPublicationSync(t *testing.T) {
	for _, tc := range []struct {
		name          string
		syncFailures  int
		cleanupFailed bool
	}{
		{"first sync fails", 1, false},
		{"sync keeps failing", 4, false},
		{"only cleanup fails", 0, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			store := openFileStore(t)
			must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
			log, err := store.OpenLog(bindingTestID)
			must(t, err)
			appendRecord(t, log, oldRecord)
			var batches []int64
			store.ObserveAppend(func(_ time.Duration, n int64) { batches = append(batches, n) })
			dir := filepath.Join(store.root, bindingTestID)
			syncFault := errors.New("directory sync failed after rename")
			attempts := 0
			store.syncBindingDir = func(path string) error {
				state, err := liveBindingState(path)
				if err != nil {
					return err
				}
				if state != nil && !state.staged {
					attempts++
					if attempts <= tc.syncFailures {
						return syncFault
					}
				}
				return syncDirectory(path)
			}
			if tc.cleanupFailed {
				store.unlinkBindingIntent = func(string) error { return fs.ErrPermission }
			}
			outcome, err := commitTestBinding(log, bindingMetadata("Read", "Write"), newRecord)
			state, stateErr := liveBindingState(dir)
			must(t, stateErr)
			if tc.syncFailures > 1 {
				if outcome != Indeterminate || attempts != 2 || !errors.Is(err, syncFault) || !errors.Is(err, ErrBindingUnconfirmed) {
					t.Fatalf("unconfirmed rename = %v, %v after %d attempts", outcome, err, attempts)
				}
				if state == nil || state.staged {
					t.Fatalf("visible rename lost its intent: %+v", state)
				}
				if meta, err := store.LoadMetadata(bindingTestID); meta != nil || !errors.Is(err, ErrRecoveryRequired) {
					t.Fatalf("metadata exposed before live confirmation: %+v, %v", meta, err)
				}
				var yielded int
				if err := log.Scan(func(json.RawMessage) bool { yielded++; return true }); yielded != 0 || !errors.Is(err, ErrRecoveryRequired) {
					t.Fatalf("history exposed before live confirmation: %d, %v", yielded, err)
				}
				if result, err := commitTestBinding(log, bindingMetadata("Write"), laterRecord); result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) || errors.Is(err, ErrBindingUnconfirmed) {
					t.Fatalf("new transaction bypassed pending publication: %v, %v", result, err)
				}
				confirmer := log.(interface{ ConfirmBinding() error })
				if err := confirmer.ConfirmBinding(); !errors.Is(err, syncFault) || attempts != 4 {
					t.Fatalf("persistent retry = %v after %d attempts", err, attempts)
				}
				state, err = liveBindingState(dir)
				must(t, err)
				if state == nil || state.staged {
					t.Fatalf("retry cleared unconfirmed intent: %+v", state)
				}
				if len(batches) != 0 {
					t.Fatalf("counted unconfirmed binding: %v", batches)
				}
				must(t, confirmer.ConfirmBinding())
			} else {
				if outcome != Committed || err != nil || attempts != tc.syncFailures+1 {
					t.Fatalf("confirmed rename = %v, %v after %d attempts", outcome, err, attempts)
				}
				if (state != nil) != tc.cleanupFailed {
					t.Fatalf("unexpected intent after confirmed rename: %+v", state)
				}
			}
			if !slices.Equal(batches, []int64{int64(len(newRecord) + 1)}) {
				t.Fatalf("binding bytes: %v", batches)
			}
			requireBinding(t, store, log, []string{"Read", "Write"}, oldRecord, newRecord)
			log.Seal()
			fresh, err := NewFile(store.root)
			must(t, err)
			reopened, err := fresh.OpenLog(bindingTestID)
			must(t, err)
			requireBinding(t, fresh, reopened, []string{"Read", "Write"}, oldRecord, newRecord)
			requireBindingFilesCleared(t, dir)
		})
	}
}

func TestFileBindingColdPublicationRequiresSync(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	child := exec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestFileBindingCrashWorker$")
	child.Env = append(os.Environ(), "WING_BINDING_TEST_ROOT="+store.root, "WING_BINDING_TEST_PHASE=after-publish")
	output, err := child.CombinedOutput()
	var exit *exec.ExitError
	if !errors.As(err, &exit) || exit.ExitCode() != 79 {
		t.Fatalf("worker did not exit after the rename: %v\n%s", err, output)
	}
	fresh, err := NewFile(store.root)
	must(t, err)
	fresh.ObserveAppend(func(time.Duration, int64) { t.Error("counted a previous process publication") })
	fault := errors.New("cold directory sync denied")
	fresh.syncBindingDir = func(string) error { return fault }
	reopened, err := fresh.OpenLog(bindingTestID)
	must(t, err)
	if meta, err := fresh.LoadMetadata(bindingTestID); meta != nil || !errors.Is(err, fault) {
		t.Fatalf("cold metadata exposed before sync: %+v, %v", meta, err)
	}
	var yielded int
	if err := reopened.Scan(func(json.RawMessage) bool { yielded++; return true }); yielded != 0 || !errors.Is(err, fault) {
		t.Fatalf("cold history exposed before sync: %d, %v", yielded, err)
	}
	dir := filepath.Join(store.root, bindingTestID)
	if _, err := os.Lstat(filepath.Join(dir, bindingIntentFile)); err != nil {
		t.Fatalf("unconfirmed cold read removed the marker: %v", err)
	}
	fresh.syncBindingDir = syncDirectory
	requireBinding(t, fresh, reopened, []string{"Read", "Write"}, oldRecord, newRecord)
	requireBindingFilesCleared(t, dir)
}

func TestSealedBindingCountsOnlyAfterColdConfirmation(t *testing.T) {
	for _, via := range []string{"read", "write", "archive", "missing intent", "no observer"} {
		t.Run(via, func(t *testing.T) {
			store := openFileStore(t)
			log, err := store.OpenLog(bindingTestID)
			must(t, err)
			appendRecord(t, log, oldRecord)
			var batches []int64
			if via != "no observer" {
				store.ObserveAppend(func(_ time.Duration, n int64) {
					if !store.layout.TryLock() {
						t.Error("cold observer ran under the layout lock")
					} else {
						store.layout.Unlock()
					}
					batches = append(batches, n)
				})
			}
			store.syncBindingDir = func(dir string) error {
				state, err := liveBindingState(dir)
				if err != nil {
					return err
				}
				if state != nil && !state.staged {
					return fs.ErrPermission
				}
				return syncDirectory(dir)
			}
			outcome, err := commitTestBinding(log, bindingMetadata("Read"), newRecord)
			if outcome != Indeterminate || !errors.Is(err, ErrBindingUnconfirmed) {
				t.Fatalf("commit = %v, %v", outcome, err)
			}
			log.Seal()
			other, err := store.OpenLog(bindingTestID)
			must(t, err)
			other.Seal()
			if pub := store.bindingPublication(bindingTestID); pub.owner != nil || pub.batch.bytes != int64(len(newRecord)+1) {
				t.Errorf("sealed binding lost its batch or retained its owner: %+v", pub)
			}
			confirm := func() error {
				switch via {
				case "write":
					return store.SaveMetadata(bindingTestID, bindingMetadata("Read"))
				case "archive":
					return store.Archive(bindingTestID, time.Now())
				}
				_, err := store.LoadMetadata(bindingTestID)
				return err
			}
			if err := confirm(); !errors.Is(err, fs.ErrPermission) || len(batches) != 0 {
				t.Fatalf("failed cold sync: %v, batches %v", err, batches)
			}
			store.syncBindingDir = syncDirectory
			store.unlinkBindingIntent = func(string) error { return fs.ErrPermission }
			if via == "missing intent" {
				must(t, os.Remove(filepath.Join(store.root, bindingTestID, bindingIntentFile)))
			}
			err = confirm()
			if via == "write" || via == "archive" {
				if !errors.Is(err, fs.ErrPermission) {
					t.Fatalf("cleanup failure: %v", err)
				}
			} else {
				must(t, err)
			}
			store.unlinkBindingIntent = os.Remove
			if via != "missing intent" && via != "no observer" && len(batches) != 1 {
				t.Errorf("sync did not count before cleanup retry: %v", batches)
			}
			must(t, confirm())
			if via != "archive" {
				must(t, confirm())
			}
			if _, exists := store.bindingPublish.Load(bindingTestID); exists {
				t.Error("stale publication after settlement")
			}
			if via == "missing intent" || via == "no observer" {
				if len(batches) != 0 {
					t.Fatalf("counted without witness: %v", batches)
				}
			} else if !slices.Equal(batches, []int64{int64(len(newRecord) + 1)}) {
				t.Fatalf("cold batches = %v, want one of %d bytes", batches, len(newRecord)+1)
			}
		})
	}
}
