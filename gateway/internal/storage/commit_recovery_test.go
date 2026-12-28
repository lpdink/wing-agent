package storage

import (
	"encoding/json"
	"errors"
	"io"
	"io/fs"
	"os"
	"slices"
	"syscall"
	"testing"
	"time"
)

func TestAppendIntentSyncFailureBeforeAndAfterHistoryWrite(t *testing.T) {
	for _, first := range []bool{true, false} {
		name := "existing"
		if first {
			name = "first"
		}
		t.Run(name, func(t *testing.T) {
			store := openFileStore(t)
			log, err := store.OpenLog(bindingTestID)
			must(t, err)
			var prefix []string
			if !first {
				appendRecord(t, log, oldRecord)
				prefix = []string{oldRecord}
			}
			dir := pathIn(store.root, bindingTestID)
			path := pathIn(dir, historyFile)
			fault := func(*os.File) error { return syscall.ENOSPC }
			checkFailure := func(want WriteResult) {
				t.Helper()
				result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(newRecord)})
				if result != want || !errors.Is(err, syscall.ENOSPC) || errors.Is(err, ErrRecoveryRequired) != (want == Indeterminate) {
					t.Fatalf("append = %v, %v; want %v with sync failure", result, err, want)
				}
				if rows := readRecords(t, log); !slices.Equal(rows, prefix) {
					t.Fatalf("unsynced append exposed: %v", rows)
				}
			}
			store.syncAppendIntent = fault
			checkFailure(NotCommitted)
			assertAbsent(t, pathIn(dir, appendIntentFile))
			if first {
				assertAbsent(t, path)
			}

			// Allow the pending witness, then lose space before recording completion.
			store.syncAppendIntent = func(f *os.File) error {
				store.syncAppendIntent = fault
				return syncAppendWitness(f)
			}
			checkFailure(Indeterminate)
			physical, err := os.ReadFile(path)
			must(t, err)
			if !slices.Equal(splitHistory(physical), append(prefix, newRecord)) {
				t.Fatalf("missing physical candidate: %s", physical)
			}
			checkFailure(Indeterminate)
			if result, err := commitTestBinding(log, bindingMetadata("Read"), laterRecord); result != Indeterminate || !errors.Is(err, syscall.ENOSPC) {
				t.Fatalf("binding bypassed unsynced intent: %v, %v", result, err)
			}
			assertHistoryBytes(t, path, physical)
			assertAbsent(t, pathIn(dir, metadataFile))
			log.Seal()
			fresh, err := NewFile(store.root)
			must(t, err)
			reader, err := fresh.OpenLog(bindingTestID)
			must(t, err)
			if got := readRecords(t, reader); !slices.Equal(got, prefix) {
				t.Fatalf("cold prefix = %v", got)
			}
			if result, err := commitTestBinding(reader, bindingMetadata("Read"), laterRecord); result != Committed || err != nil {
				t.Fatalf("binding after repair: %v, %v", result, err)
			}
			requireBinding(t, fresh, reader, []string{"Read"}, append(prefix, laterRecord)...)
			assertAbsent(t, pathIn(dir, appendIntentFile))
		})
	}
}

func TestUnreadableAppendWitnessIsolatesSessionUntilRepair(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata("healthy", Metadata{Tags: []string{"keep"}}))
	dir := pathIn(store.root, bindingTestID)
	path, intent := pathIn(dir, historyFile), pathIn(dir, appendIntentFile)
	physical := []byte(oldRecord + "\n" + newRecord + "\n")
	writeAt(t, path, physical)
	writeAt(t, intent, []byte(`{"confirmed":true}`))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	check := func(err error) {
		t.Helper()
		if !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, ErrInvalidRecord) {
			t.Fatalf("lost recovery cause: %v", err)
		}
	}
	_, err = store.Exists(bindingTestID)
	check(err)
	pending, err := store.RequiresRecovery(bindingTestID)
	check(err)
	if !pending {
		t.Fatal("missing boundary reported as settled")
	}
	check(log.Scan(func(json.RawMessage) bool { t.Fatal("exposed unknown prefix"); return false }))
	rows, err := store.ReadSummaries(t.Context(), nil)
	must(t, err)
	if len(rows) != 1 || rows[0].ID != "healthy" {
		t.Fatalf("listing while damaged: %+v", rows)
	}
	result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(laterRecord)})
	check(err)
	bound, err := commitTestBinding(log, bindingMetadata("Write"), laterRecord)
	check(err)
	if result != Indeterminate || bound != Indeterminate {
		t.Fatalf("write outcomes: %v, %v", result, bound)
	}
	check(store.Archive(bindingTestID, time.Now()))
	assertHistoryBytes(t, path, physical)
	assertAbsent(t, pathIn(dir, metadataFile))
	must(t, store.writeAppendIntent(dir, historyAppendIntent{PreviousSize: int64(len(oldRecord) + 1)}))
	appendRecord(t, log, laterRecord)
	assertHistoryBytes(t, path, []byte(oldRecord+"\n"+laterRecord+"\n"))
	must(t, store.Archive(bindingTestID, time.Now()))
	entries, err := store.ListArchived()
	must(t, err)
	if len(entries) != 1 || entries[0].Name == nil || *entries[0].Name != "confirmed" {
		t.Fatalf("archive after repair: %+v", entries)
	}
}

func TestBindingConfirmationRequiresOwnerAndPublicationWitness(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	store.syncBindingDir = func(dir string) error {
		state, err := liveBindingState(dir)
		must(t, err)
		if state != nil && !state.staged {
			return fs.ErrPermission
		}
		return syncDirectory(dir)
	}
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Indeterminate || !errors.Is(err, ErrBindingUnconfirmed) {
		t.Fatalf("expected unconfirmed binding: %v, %v", result, err)
	}
	store.syncBindingDir = syncDirectory
	other, err := store.OpenLog(bindingTestID)
	must(t, err)
	if err := other.(*fileLog).ConfirmBinding(); !errors.Is(err, ErrBindingUnconfirmed) {
		t.Fatalf("foreign confirmation: %v", err)
	}
	if pending, err := store.RequiresRecovery(bindingTestID); !pending || err != nil {
		t.Fatalf("live pending: %t, %v", pending, err)
	}
	if err := store.Archive(bindingTestID, time.Now()); !errors.Is(err, ErrRecoveryRequired) {
		t.Fatalf("archive raced past owner: %v", err)
	}
	intent := pathIn(pathIn(store.root, bindingTestID), bindingIntentFile)
	must(t, os.Rename(intent, intent+".saved"))
	if err := log.(*fileLog).ConfirmBinding(); !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, ErrBindingUnconfirmed) {
		t.Fatalf("confirmation without witness: %v", err)
	}
	if rows, err := store.ReadSummaries(t.Context(), nil); err != nil || len(rows) != 0 {
		t.Fatalf("unconfirmed binding listed: %+v, %v", rows, err)
	}
	must(t, os.Rename(intent+".saved", intent))
	must(t, log.(*fileLog).ConfirmBinding())
	requireBinding(t, store, other, []string{"Write"}, oldRecord, newRecord)
	must(t, store.Archive(bindingTestID, time.Now()))
	must(t, store.Unarchive(bindingTestID))
	if err := log.(*fileLog).ConfirmBinding(); !errors.Is(err, ErrSealed) {
		t.Fatalf("stale owner after restore: %v", err)
	}
	if result, err := commitTestBinding(other, bindingMetadata(), laterRecord); result != NotCommitted || !errors.Is(err, ErrSealed) {
		t.Fatalf("stale write after restore: %v, %v", result, err)
	}
	fresh, err := store.OpenLog(bindingTestID)
	must(t, err)
	requireBinding(t, store, fresh, []string{"Write"}, oldRecord, newRecord)
}

func TestColdAppendConfirmationMustSurviveCleanupFailure(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	store.unlinkAppendIntent = func(string) error { return fs.ErrPermission }
	appendRecord(t, log, oldRecord)
	log.Seal()
	dir := pathIn(store.root, bindingTestID)
	intent := pathIn(dir, appendIntentFile)
	original, err := os.ReadFile(intent)
	must(t, err)
	fresh, err := NewFile(store.root)
	must(t, err)
	fresh.syncAppendDir = func(string) error { return syscall.EIO }
	reader, err := fresh.OpenLog(bindingTestID)
	must(t, err)
	if listed, err := fresh.IsListedSession(bindingTestID); listed || !errors.Is(err, ErrRecoveryRequired) {
		t.Fatalf("unconfirmed publication listed: %t, %v", listed, err)
	}
	if rows, err := fresh.ReadSummaries(t.Context(), nil); len(rows) != 0 || err != nil {
		t.Fatalf("unconfirmed summary: %+v, %v", rows, err)
	}
	if result, err := reader.AppendBatch([]json.RawMessage{json.RawMessage(newRecord)}); result != Indeterminate || !errors.Is(err, syscall.EIO) {
		t.Fatalf("append before confirmation: %v, %v", result, err)
	}
	assertHistoryBytes(t, intent, original)
	assertHistoryBytes(t, pathIn(dir, historyFile), []byte(oldRecord+"\n"))
	fresh.syncAppendDir = syncDirectory
	appendRecord(t, reader, newRecord)
	assertAbsent(t, intent)
	assertHistoryBytes(t, pathIn(dir, historyFile), []byte(oldRecord+"\n"+newRecord+"\n"))
}

func TestTruncatedBindingPrefixMustBeRestoredBeforeRollback(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	dir := pathIn(store.root, bindingTestID)
	history := pathIn(dir, historyFile)
	writeAt(t, history, []byte(oldRecord[:8]))
	writeAt(t, pathIn(dir, bindingStageFile), []byte(`{"tools":["Write"]}`))
	witness := pathIn(dir, bindingIntentFile)
	writeAt(t, witness, []byte(`{"previous_size":null}`))
	if meta, err := store.LoadMetadata(bindingTestID); meta != nil || !errors.Is(err, ErrRecoveryRequired) {
		t.Fatalf("metadata with unknown boundary: %+v, %v", meta, err)
	}
	if rows, err := store.ReadSummaries(t.Context(), nil); len(rows) != 0 || err != nil {
		t.Fatalf("invalid witness leaked summary: %+v, %v", rows, err)
	}
	data, err := json.Marshal(map[string]int{"previous_size": len(oldRecord) + 1})
	must(t, err)
	writeAt(t, witness, data)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	if result, err := commitTestBinding(log, bindingMetadata(), newRecord); result != Indeterminate || !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatalf("binding with short history: %v, %v", result, err)
	}
	assertHistoryBytes(t, history, []byte(oldRecord[:8]))
	writeAt(t, history, []byte(oldRecord+"\n"+newRecord+"\n"))
	store.syncBindingDir = func(string) error { return syscall.EIO }
	if err := store.SaveMetadata(bindingTestID, bindingMetadata()); !errors.Is(err, syscall.EIO) {
		t.Fatalf("metadata crossed unsynced rollback: %v", err)
	}
	store.syncBindingDir = syncDirectory
	store.unlinkBindingIntent = func(string) error { return fs.ErrPermission }
	if err := store.SaveMetadata(bindingTestID, bindingMetadata()); !errors.Is(err, fs.ErrPermission) {
		t.Fatalf("metadata crossed failed intent removal: %v", err)
	}
	assertHistoryBytes(t, witness, data)
	requireBinding(t, store, log, []string{"Read"}, oldRecord)
	store.unlinkBindingIntent = syscall.Unlink
	appendRecord(t, log, laterRecord)
	requireBinding(t, store, log, []string{"Read"}, oldRecord, laterRecord)
	requireBindingFilesCleared(t, dir)
}

func TestAppendCompletionFailureSettlesBeforeNextWrite(t *testing.T) {
	for _, failRearm := range []bool{false, true} {
		name := "pending witness restored"
		if failRearm {
			name = "history rolled back"
		}
		t.Run(name, func(t *testing.T) {
			store := openFileStore(t)
			log, err := store.OpenLog(bindingTestID)
			must(t, err)
			appendRecord(t, log, oldRecord)
			store.syncAppendDir = func(dir string) error {
				intent, err := liveAppendIntent(dir)
				must(t, err)
				if intent != nil && intent.Confirmed {
					if failRearm {
						store.syncAppendIntent = func(*os.File) error { return syscall.ENOSPC }
					}
					return syscall.EIO
				}
				return syncDirectory(dir)
			}
			result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(newRecord)})
			if !errors.Is(err, syscall.EIO) || errors.Is(err, ErrAppendPublicationUnknown) {
				t.Fatalf("unexpected completion failure: %v, %v", result, err)
			}
			if failRearm {
				if result != NotCommitted || !errors.Is(err, syscall.ENOSPC) {
					t.Fatalf("definite rollback: %v, %v", result, err)
				}
			} else if result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) {
				t.Fatalf("pending rollback: %v, %v", result, err)
			}
			if pending, err := store.RequiresRecovery(bindingTestID); err != nil || pending == failRearm {
				t.Fatalf("recovery status: %t, %v", pending, err)
			}
			if rows := readRecords(t, log); !slices.Equal(rows, []string{oldRecord}) {
				t.Fatalf("unconfirmed candidate visible: %v", rows)
			}
			store.syncAppendDir, store.syncAppendIntent = syncDirectory, syncAppendWitness
			appendRecord(t, log, laterRecord)
			assertHistoryBytes(t, pathIn(pathIn(store.root, bindingTestID), historyFile), []byte(oldRecord+"\n"+laterRecord+"\n"))
		})
	}
}

func TestArchiveBindingRecoveryEvidence(t *testing.T) {
	store := openFileStore(t)
	var kinds []string
	store.ObserveErrors(func(kind string) { kinds = append(kinds, kind) })
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	path := pathIn(pathIn(store.root, bindingTestID), bindingIntentFile)
	must(t, os.Symlink("unreadable", path))
	if err := store.Archive(bindingTestID, time.Now()); !errors.Is(err, syscall.ELOOP) || len(kinds) != 0 {
		t.Fatalf("read failure: %v, %v", err, kinds)
	}
	must(t, os.Remove(path))
	writeAt(t, path, []byte(`{`))
	if err := store.Archive(bindingTestID, time.Now()); !errors.Is(err, ErrInvalidRecord) || !slices.Equal(kinds, []string{"write_uncertain"}) {
		t.Fatalf("invalid witness: %v, %v", err, kinds)
	}
	writeAt(t, path, []byte(`{"previous_size":0}`))
	store.syncBindingDir = func(string) error { return fs.ErrPermission }
	if err := store.Archive(bindingTestID, time.Now()); !errors.Is(err, fs.ErrPermission) || !slices.Equal(kinds, []string{"write_uncertain", "write_uncertain"}) {
		t.Fatalf("unconfirmed publication: %v, %v", err, kinds)
	}
}
