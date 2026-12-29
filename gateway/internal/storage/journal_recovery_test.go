package storage

import (
	"encoding/json"
	"errors"
	"io"
	"io/fs"
	"os"
	"slices"
	"strings"
	"syscall"
	"testing"
)

func TestFirstAppendRetryCannotBypassDirectorySync(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	dir := pathIn(store.root, bindingTestID)
	path := pathIn(dir, historyFile)
	failRoot := true
	store.syncAppendDir = func(name string) error {
		if failRoot && name == store.root {
			return syscall.EIO
		}
		if _, err := os.Stat(path); name == dir && err == nil {
			return syscall.EIO
		}
		return syncDirectory(name)
	}
	try := func(record string, want WriteResult, cause error) {
		t.Helper()
		result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(record)})
		if result != want || !errors.Is(err, cause) || errors.Is(err, ErrRecoveryRequired) != (want == Indeterminate) {
			t.Fatalf("append = %v, %v; want %v with %v", result, err, want, cause)
		}
		if rows := readRecords(t, log); len(rows) != 0 {
			t.Fatalf("unconfirmed rows: %v", rows)
		}
	}
	// Before publication a failed parent sync is definitive. After rename the same failure must preserve uncertainty.
	try(oldRecord, NotCommitted, syscall.EIO)
	assertAbsent(t, path)
	failRoot = false
	try(oldRecord, Indeterminate, syscall.EIO)
	failRoot = true
	try(laterRecord, Indeterminate, syscall.EIO)
	store.syncAppendDir = syncDirectory
	store.unlinkHistory = func(string) error { return fs.ErrPermission }
	try(laterRecord, Indeterminate, fs.ErrPermission)
	assertHistoryBytes(t, path, []byte(oldRecord+"\n"))
	log.Seal()
	fresh, err := NewFile(store.root)
	must(t, err)
	reader, err := fresh.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, reader, laterRecord)
	assertHistoryBytes(t, path, []byte(laterRecord+"\n"))
}

func TestBindingWaitsForDurableAppendRollback(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	dir := pathIn(store.root, bindingTestID)
	path := pathIn(dir, historyFile)
	// Fail completion after the history itself reached disk.
	store.syncAppendHistory = func(f *os.File) error {
		store.syncAppendIntent = func(*os.File) error { return syscall.ENOSPC }
		return syncAppendHistory(f)
	}
	result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(newRecord)})
	if result != Indeterminate || !errors.Is(err, syscall.ENOSPC) {
		t.Fatalf("append = %v, %v", result, err)
	}
	assertHistoryBytes(t, path, []byte(oldRecord+"\n"+newRecord+"\n"))
	must(t, os.Rename(dir, dir+".offline"))
	err = log.Scan(func(json.RawMessage) bool { t.Fatal("read past missing history"); return false })
	if !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("lost prefix treated as empty: %v", err)
	}
	must(t, os.Rename(dir+".offline", dir))
	store.syncAppendHistory, store.syncAppendIntent = syncAppendHistory, syncAppendWitness
	store.unlinkAppendIntent = func(name string) error {
		store.syncAppendDir = func(string) error { return syscall.EIO }
		return syscall.Unlink(name)
	}
	result, err = commitTestBinding(log, bindingMetadata("Write"), laterRecord)
	if result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, syscall.EIO) {
		t.Fatalf("binding crossed unsynced intent removal: %v, %v", result, err)
	}
	requireBinding(t, store, log, []string{"Read"}, oldRecord)
	assertHistoryBytes(t, path, []byte(oldRecord+"\n"))
	store.syncAppendDir, store.unlinkAppendIntent = syncDirectory, syscall.Unlink
	if result, err := commitTestBinding(log, bindingMetadata("Write"), laterRecord); result != Committed || err != nil {
		t.Fatalf("binding retry: %v, %v", result, err)
	}
	requireBinding(t, store, log, []string{"Write"}, oldRecord, laterRecord)
}

func TestColdBindingRollsBackTornHistory(t *testing.T) {
	for _, interrupted := range []string{"append", "binding"} {
		t.Run(interrupted, func(t *testing.T) {
			store := openFileStore(t)
			must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
			dir := pathIn(store.root, bindingTestID)
			path := pathIn(dir, historyFile)
			prefix := oldRecord + "\n"
			// Match the on-disk witnesses injected by test_history_write_recovery.py.
			intent, err := json.Marshal(map[string]int{"previous_size": len(prefix)})
			must(t, err)
			if interrupted == "binding" {
				writeAt(t, pathIn(dir, ".wing-binding-intent"), intent)
				writeAt(t, pathIn(dir, ".wing-binding-metadata"), []byte(`{"tools":["Bash"]}`))
			} else {
				writeAt(t, pathIn(dir, ".wing-history-append"), intent)
			}
			// The uncommitted batch includes a complete record before its torn tail.
			writeAt(t, path, []byte(prefix+newRecord+"\n"+`{"role":"user","content":"abandoned`))
			fresh, err := NewFile(store.root)
			must(t, err)
			log, err := fresh.OpenLog(bindingTestID)
			must(t, err)
			var projected string
			must(t, ScanWithProjection(log, func(snapshot *io.SectionReader) (bool, error) {
				data, err := io.ReadAll(snapshot)
				projected = string(data)
				return true, err
			}, func(json.RawMessage) bool { t.Fatal("unexpected rescan"); return false }))
			if projected != prefix {
				t.Fatalf("projected unconfirmed rows: %q", projected)
			}
			requireBinding(t, fresh, log, []string{"Read"}, oldRecord)
			if result, err := commitTestBinding(log, bindingMetadata("Read", "Write"), laterRecord); result != Committed || err != nil {
				t.Fatalf("binding after restart: %v, %v", result, err)
			}
			assertHistoryBytes(t, path, []byte(prefix+laterRecord+"\n"))
			requireBinding(t, fresh, log, []string{"Read", "Write"}, oldRecord, laterRecord)
		})
	}
}

func TestColdWriterMustConfirmPublishedBindingBeforeAppending(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	store.syncBindingDir = func(dir string) error {
		state, err := liveBindingState(dir)
		must(t, err)
		if state != nil && !state.staged {
			return syscall.EIO
		}
		return syncDirectory(dir)
	}
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != Indeterminate || !errors.Is(err, ErrBindingUnconfirmed) {
		t.Fatalf("publication = %v, %v", result, err)
	}
	log.Seal()
	fresh, err := NewFile(store.root)
	must(t, err)
	writer, err := fresh.OpenLog(bindingTestID)
	must(t, err)
	fresh.syncBindingDir = func(string) error { return syscall.EIO }
	result, err := writer.AppendBatch([]json.RawMessage{json.RawMessage(laterRecord)})
	if result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, syscall.EIO) {
		t.Fatalf("cold append bypassed confirmation: %v, %v", result, err)
	}
	assertHistoryBytes(t, pathIn(pathIn(store.root, bindingTestID), historyFile), []byte(oldRecord+"\n"+newRecord+"\n"))
	fresh.syncBindingDir = syncDirectory
	appendRecord(t, writer, laterRecord)
	requireBinding(t, fresh, writer, []string{"Write"}, oldRecord, newRecord, laterRecord)
}

func TestBindingDetectsTruncationBetweenIntentAndAppend(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	appendRecord(t, log, oldRecord)
	path := pathIn(pathIn(store.root, bindingTestID), historyFile)
	store.syncBindingDir = func(dir string) error {
		state, err := liveBindingState(dir)
		must(t, err)
		if state != nil && state.staged {
			store.syncBindingDir = syncDirectory
			must(t, os.Truncate(path, 1))
		}
		return syncDirectory(dir)
	}
	result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord)
	if result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatalf("truncated binding: %v, %v", result, err)
	}
	assertHistoryBytes(t, path, []byte(oldRecord[:1]))
	writeAt(t, path, []byte(oldRecord+"\n"))
	appendRecord(t, log, laterRecord)
	requireBinding(t, store, log, []string{"Read"}, oldRecord, laterRecord)
}

func TestScanRejectsShortReadAfterSnapshot(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	large := `{"role":"assistant","content":"` + strings.Repeat("x", 128<<10) + `"}`
	appendRecord(t, log, large)
	path := pathIn(pathIn(store.root, bindingTestID), historyFile)
	var seen []string
	err = log.Scan(func(row json.RawMessage) bool {
		seen = append(seen, string(row))
		if len(seen) == 1 {
			must(t, os.Truncate(path, int64(len(oldRecord)+1)))
		}
		return true
	})
	// A reader that buffered the entire snapshot may still deliver both records.
	if err == nil {
		if !slices.Equal(seen, []string{oldRecord, large}) {
			t.Fatalf("successful scan silently lost data (%d records)", len(seen))
		}
	} else if !errors.Is(err, io.ErrUnexpectedEOF) || !slices.Equal(seen, []string{oldRecord}) {
		t.Fatalf("interrupted scan = %d records, %v", len(seen), err)
	}
	appendRecord(t, log, laterRecord)
	if rows := readRecords(t, log); !slices.Equal(rows, []string{oldRecord, laterRecord}) {
		t.Fatalf("after retry: %v", rows)
	}
}

func TestEmptyAppendAndStoppedScanPreserveBinding(t *testing.T) {
	for _, store := range []testStore{NewMemory(), openFileStore(t)} {
		t.Run(store.Name(), func(t *testing.T) {
			log, err := store.OpenLog(bindingTestID)
			must(t, err)
			if result, err := log.AppendBatch(nil); result != Committed || err != nil {
				t.Fatalf("empty batch: %v, %v", result, err)
			}
			if ok, err := store.Exists(bindingTestID); ok || err != nil {
				t.Fatalf("empty batch materialized session: %t, %v", ok, err)
			}
			if meta, err := store.LoadMetadata(bindingTestID); meta != nil || err != nil {
				t.Fatalf("unexpected metadata: %+v, %v", meta, err)
			}
			appendRecord(t, log, oldRecord)
			if result, err := commitTestBinding(log, bindingMetadata("Read"), newRecord); result != Committed || err != nil {
				t.Fatalf("binding: %v, %v", result, err)
			}
			var seen []string
			must(t, log.Scan(func(row json.RawMessage) bool {
				seen = append(seen, string(row))
				row[0] = '!'
				return false
			}))
			if !slices.Equal(seen, []string{oldRecord}) {
				t.Fatalf("scan ignored stop: %v", seen)
			}
			requireBinding(t, store, log, []string{"Read"}, oldRecord, newRecord)
		})
	}
}

func TestObstructedHistoryRejectsBothWritersBeforePublication(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	path := pathIn(pathIn(store.root, bindingTestID), historyFile)
	must(t, os.Rename(path, path+".saved"))
	must(t, os.Mkdir(path, 0o700))
	err = log.Scan(func(json.RawMessage) bool { t.Fatal("unexpected record"); return false })
	if err == nil || errors.Is(err, ErrRecoveryRequired) || !strings.Contains(err.Error(), "not a regular file") {
		t.Fatalf("scan of history directory: %v", err)
	}
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(laterRecord)}); result != NotCommitted || !errors.Is(err, syscall.EISDIR) {
		t.Fatalf("ordinary append: %v, %v", result, err)
	}
	if result, err := commitTestBinding(log, bindingMetadata("Write"), newRecord); result != NotCommitted || !errors.Is(err, fs.ErrInvalid) {
		t.Fatalf("binding: %v, %v", result, err)
	}
	must(t, os.Remove(path))
	must(t, os.Rename(path+".saved", path))
	requireBinding(t, store, log, []string{"Read"}, oldRecord)
	if pending, err := store.RequiresRecovery(bindingTestID); pending || err != nil {
		t.Fatalf("rejected write requires recovery: %t, %v", pending, err)
	}
}

func TestProjectionFallbackUsesSameConfirmedSnapshot(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	var rows []string
	must(t, ScanWithProjection(log, func(snapshot *io.SectionReader) (bool, error) {
		_, err := io.Copy(io.Discard, snapshot)
		must(t, err)
		appendRecord(t, log, newRecord)
		return false, nil
	}, func(row json.RawMessage) bool {
		rows = append(rows, string(row))
		return true
	}))
	if !slices.Equal(rows, []string{oldRecord}) || !slices.Equal(readRecords(t, log), []string{oldRecord, newRecord}) {
		t.Fatalf("fallback crossed append boundary: %v", rows)
	}
	err = ScanWithProjection(log, func(*io.SectionReader) (bool, error) {
		return false, syscall.EIO
	}, func(json.RawMessage) bool { t.Fatal("retried after read failure"); return false })
	if !errors.Is(err, syscall.EIO) {
		t.Fatalf("lost projection failure: %v", err)
	}
}

func TestProjectionRequiresReadablePlainHistory(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	dir := pathIn(store.root, bindingTestID)
	scan := func() error {
		return ScanWithProjection(log, func(*io.SectionReader) (bool, error) {
			t.Fatal("unexpected access to raw history")
			return false, nil
		}, func(json.RawMessage) bool { return true })
	}
	packed := packedBytes(t, []byte(oldRecord+"\n"))
	writeAt(t, pathIn(dir, historyGzip), packed)
	must(t, scan())
	writeAt(t, pathIn(dir, historyGzip), packed[:len(packed)-1])
	if err := scan(); err == nil {
		t.Fatal("accepted a truncated gzip trailer")
	}
	path := pathIn(dir, historyFile)
	writeAt(t, path, []byte(oldRecord))
	must(t, os.Chmod(path, 0))
	if err := scan(); !errors.Is(err, fs.ErrPermission) {
		t.Fatalf("read inaccessible log: %v", err)
	}
}
