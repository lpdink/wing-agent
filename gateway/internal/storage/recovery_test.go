package storage

import (
	"encoding/json"
	"errors"
	"io"
	"io/fs"
	"os"
	"slices"
	"testing"
	"time"
)

func TestAppendRecovery(t *testing.T) {
	failure := errors.New("injected history sync failure")
	truncation := errors.New("injected truncation failure")
	for _, fault := range []string{"sync during append", "truncate during rollback", "sync during rollback"} {
		t.Run(fault, func(t *testing.T) {
			store := openFileStore(t)
			var uncertain int
			store.ObserveErrors(func(kind string) {
				if kind != "write_uncertain" {
					t.Errorf("unexpected error %s", kind)
				}
				uncertain++
			})
			writer, err := store.OpenLog("history")
			must(t, err)
			reader, err := store.OpenLog("history")
			must(t, err)
			appendRecord(t, writer, `{"confirmed":true}`)
			history := pathIn(pathIn(store.root, "history"), historyFile)
			before, err := os.ReadFile(history)
			must(t, err)
			syncAppendHistory, syncHistory := store.syncAppendHistory, store.syncHistory
			store.syncAppendHistory = func(*os.File) error { return failure }
			if fault == "sync during rollback" {
				store.syncHistory = func(*os.File) error { return failure }
			}
			if fault == "truncate during rollback" {
				store.truncateHistory = func(*os.File, int64) error { return truncation }
			}
			result, err := writer.AppendBatch([]json.RawMessage{json.RawMessage(`{"unconfirmed":true}`), json.RawMessage(`{"also_unconfirmed":true}`)})
			if fault == "sync during append" {
				if result != NotCommitted || !errors.Is(err, failure) {
					t.Fatalf("expected definite rollback, got %v %v", result, err)
				}
			} else {
				if result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) || !errors.Is(err, failure) {
					t.Fatalf("expected uncertain outcome, got %v %v", result, err)
				}
				if err := store.Archive("history", time.Now()); !errors.Is(err, ErrRecoveryRequired) {
					t.Fatal(err)
				}
				if result, err = reader.AppendBatch([]json.RawMessage{json.RawMessage(`{"new":true}`)}); result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) {
					t.Fatalf("write skipped recovery: %v %v", result, err)
				}
			}
			// Only an indeterminate append, the blocked archive and a failed recovery count.
			if fault == "sync during append" && uncertain != 0 || fault != "sync during append" && uncertain != 3 {
				t.Fatalf("write_uncertain = %d", uncertain)
			}
			if records := readRecords(t, reader); len(records) != 1 || records[0] != `{"confirmed":true}` {
				t.Fatal(records)
			}
			after, err := os.ReadFile(history)
			must(t, err)
			if (len(after) > len(before)) != (fault == "truncate during rollback") {
				t.Fatalf("unexpected physical history size: %d -> %d", len(before), len(after))
			}
			store.syncAppendHistory, store.syncHistory = syncAppendHistory, syncHistory
			store.truncateHistory = (*os.File).Truncate
			appendRecord(t, reader, `{"recovered":true}`)
			if records := readRecords(t, writer); len(records) != 2 || records[1] != `{"recovered":true}` {
				t.Fatal(records)
			}
			pending, err := store.RequiresRecovery("history")
			must(t, err)
			if pending {
				t.Fatal("successful retry left recovery offset")
			}
		})
	}
}

func TestRecoveryRefusesMissingConfirmedPrefix(t *testing.T) {
	store := openFileStore(t)
	var kinds []string
	store.ObserveErrors(func(kind string) { kinds = append(kinds, kind) })
	log, err := store.OpenLog("history")
	must(t, err)
	appendRecord(t, log, `{"confirmed":true}`)
	fault := errors.New("disk fault")
	syncAppendHistory := store.syncAppendHistory
	store.syncAppendHistory = func(*os.File) error { return fault }
	store.truncateHistory = func(*os.File, int64) error { return fault }
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"unconfirmed":true}`)}); result != Indeterminate || !errors.Is(err, ErrRecoveryRequired) {
		t.Fatalf("could not establish recovery prefix: %v %v", result, err)
	}
	path := pathIn(pathIn(store.root, "history"), historyFile)
	must(t, os.Truncate(path, 0))
	if err := log.Scan(func(json.RawMessage) bool { t.Fatal("read through lost prefix"); return false }); !errors.Is(err, ErrRecoveryRequired) {
		t.Fatal(err)
	}
	must(t, os.Remove(path))
	if err := log.Scan(func(json.RawMessage) bool { return false }); !errors.Is(err, ErrRecoveryRequired) {
		t.Fatal(err)
	}
	if !slices.Equal(kinds, []string{"write_uncertain", "write_uncertain", "write_uncertain"}) {
		t.Fatal(kinds)
	}
	store.syncAppendHistory = syncAppendHistory
	store.truncateHistory = (*os.File).Truncate
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"unsafe":true}`)}); result != Indeterminate || !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("append bypassed missing confirmed prefix: %v %v", result, err)
	}
	if _, err := os.Stat(path); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("append recreated history: %v", err)
	}
}

func TestFirstFailedBatchDoesNotMaterializeHistory(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog("draft")
	must(t, err)
	failed := errors.New("first sync failed")
	store.syncHistory = func(*os.File) error { return failed }
	for range 2 {
		result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"role":"user","content":"failed to write"}`)})
		if result != NotCommitted || !errors.Is(err, failed) {
			t.Fatalf("first append returned %v, %v", result, err)
		}
		exists, err := store.Exists("draft")
		must(t, err)
		listed, err := store.IsListedSession("draft")
		must(t, err)
		entries, err := os.ReadDir(pathIn(store.root, "draft"))
		must(t, err)
		if exists || listed || len(readRecords(t, log)) != 0 || len(entries) != 0 {
			t.Fatalf("failed first write became visible: %t %t %v", exists, listed, entries)
		}
	}
	store.syncHistory = (*os.File).Sync
	appendRecord(t, log, `{"role":"user","content":"committed"}`)
	exists, err := store.Exists("draft")
	must(t, err)
	listed, err := store.IsListedSession("draft")
	must(t, err)
	if !exists || !listed {
		t.Fatal("committed history did not materialize draft")
	}
	writeAt(t, pathIn(pathIn(store.root, "existing-empty"), historyFile), nil)
	exists, err = store.Exists("existing-empty")
	must(t, err)
	if !exists {
		t.Fatal("existing zero-length Python history was hidden")
	}
}

func TestFirstAppendRequiresHistoryNameSyncBeforeConfirmation(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog("draft")
	must(t, err)
	fault := errors.New("history directory sync failed")
	store.syncAppendDir = func(dir string) error {
		if _, err := os.Stat(pathIn(dir, historyFile)); err == nil {
			return fault
		}
		return syncDirectory(dir)
	}
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"text":"first"}`)}); result != Indeterminate || !errors.Is(err, fault) {
		t.Fatalf("first append returned %v, %v", result, err)
	}
	cold, err := NewFile(store.root)
	must(t, err)
	reader, err := cold.OpenLog("draft")
	must(t, err)
	if rows := readRecords(t, reader); len(rows) != 0 {
		t.Fatalf("cold reader saw unconfirmed first history: %v", rows)
	}
	appendRecord(t, reader, `{"text":"retry"}`)
	if rows := readRecords(t, reader); len(rows) != 1 || rows[0] != `{"text":"retry"}` {
		t.Fatalf("history after retry: %v", rows)
	}
}

func TestSlowHistorySyncIsolatesOnlyItsSession(t *testing.T) {
	store := openFileStore(t)
	slow, err := store.OpenLog("slow")
	must(t, err)
	fast, err := store.OpenLog("fast")
	must(t, err)
	appendRecord(t, slow, `{"known":true}`)
	appendRecord(t, fast, `{"known":true}`)
	syncing := make(chan struct{})
	release := make(chan struct{})
	syncAppendHistory := store.syncAppendHistory
	store.syncAppendHistory = func(file *os.File) error {
		if file.Name() == pathIn(pathIn(store.root, "slow"), historyFile) {
			close(syncing)
			<-release
		}
		return syncAppendHistory(file)
	}
	slowDone := make(chan error, 1)
	go func() {
		_, err := slow.AppendBatch([]json.RawMessage{json.RawMessage(`{"second":true}`)})
		slowDone <- err
	}()
	<-syncing
	fastDone := make(chan error, 1)
	go func() {
		_, err := fast.AppendBatch([]json.RawMessage{json.RawMessage(`{"second":true}`)})
		if err == nil {
			err = fast.Scan(func(json.RawMessage) bool { return true })
		}
		fastDone <- err
	}()
	select {
	case err = <-fastDone:
		close(release)
		must(t, err)
	case <-time.After(time.Second):
		close(release)
		t.Fatal("different session was blocked by slow sync")
	}
	must(t, <-slowDone)
}

func TestPartialSecondRecordRollsBackEntireBatch(t *testing.T) {
	store := openFileStore(t)
	writer, err := store.OpenLog("write-fault")
	must(t, err)
	appendRecord(t, writer, `{"confirmed":true}`)
	store.ObserveAppend(func(time.Duration, int64) { t.Error("counted a rolled back batch") })
	writes := 0
	fault := errors.New("disk filled")
	store.writeHistory = func(file *os.File, buffer []byte) (int, error) {
		writes++
		if writes != 2 {
			return file.Write(buffer)
		}
		count, err := file.Write(buffer[:len(buffer)/2])
		return count, errors.Join(err, fault)
	}
	result, err := writer.AppendBatch([]json.RawMessage{json.RawMessage(`{"whole":true}`), json.RawMessage(`{"partial":true}`)})
	if result != NotCommitted || !errors.Is(err, fault) {
		t.Fatalf("partial batch reported %v, %v", result, err)
	}
	cold, err := NewFile(store.root)
	must(t, err)
	reader, err := cold.OpenLog("write-fault")
	must(t, err)
	if records := readRecords(t, reader); len(records) != 1 || records[0] != `{"confirmed":true}` {
		t.Fatalf("reopened history retains failed batch: %v", records)
	}
}

func TestAppendObservesOnlyCommittedJSONLBytes(t *testing.T) {
	store := openFileStore(t)
	writeAt(t, pathIn(pathIn(store.root, "session"), historyFile), []byte(oldRecord))
	writer, err := store.OpenLog("session")
	must(t, err)
	var batches []int64
	store.ObserveAppend(func(elapsed time.Duration, n int64) {
		if elapsed <= 0 {
			t.Errorf("elapsed = %v", elapsed)
		}
		batches = append(batches, n)
	})
	_, err = writer.AppendBatch(nil)
	must(t, err)
	records := []json.RawMessage{json.RawMessage(`{ "text": "中文" }`), json.RawMessage(`{}`)}
	store.writeHistory = func(file *os.File, line []byte) (int, error) { return file.Write(line[:1]) }
	if result, err := writer.AppendBatch(records); result != NotCommitted || !errors.Is(err, io.ErrShortWrite) {
		t.Fatalf("short write: %v, %v", result, err)
	}
	store.writeHistory = (*os.File).Write
	_, err = writer.AppendBatch(records)
	must(t, err)
	const payload = "\n{\"text\":\"中文\"}\n{}\n"
	if len(batches) != 1 || batches[0] != int64(len(payload)) {
		t.Fatalf("batch sizes = %v", batches)
	}
	assertHistoryBytes(t, pathIn(pathIn(store.root, "session"), historyFile), []byte(oldRecord+payload))
}

func TestSealedFileRejectsWritesWithoutCountingDeletes(t *testing.T) {
	// Python FileMessageLog.delete_aux rejects a sealed delete without recording a dropped write.
	store := openFileStore(t)
	var kinds []string
	store.ObserveErrors(func(kind string) { kinds = append(kinds, kind) })
	log, err := store.OpenLog("sealed")
	must(t, err)
	log.Seal()
	_, appendErr := log.AppendBatch([]json.RawMessage{json.RawMessage(oldRecord)})
	for _, err := range []error{appendErr, log.WriteAux("pending_compact", json.RawMessage(`{}`)), log.DeleteAux("pending_compact")} {
		if !errors.Is(err, ErrSealed) {
			t.Fatalf("expected ErrSealed, got %v", err)
		}
	}
	if !slices.Equal(kinds, []string{"sealed_drop", "sealed_drop"}) {
		t.Fatal(kinds)
	}
}
