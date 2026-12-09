package storage

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"testing"
	"time"
)

func TestAppendRecovery(t *testing.T) {
	failure := errors.New("injected history sync failure")
	truncation := errors.New("injected truncation failure")
	for _, fault := range []string{"sync during append", "truncate during rollback", "sync during rollback"} {
		t.Run(fault, func(t *testing.T) {
			store := openFileStore(t)
			writer, err := store.OpenLog("history")
			must(t, err)
			reader, err := store.OpenLog("history")
			must(t, err)
			appendRecord(t, writer, `{"confirmed":true}`)
			history := pathIn(pathIn(store.root, "history"), historyFile)
			before, err := os.ReadFile(history)
			must(t, err)
			syncs := 0
			store.syncHistory = func(file *os.File) error {
				syncs++
				if syncs == 1 || fault == "sync during rollback" {
					return failure
				}
				return file.Sync()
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
			if records := readRecords(t, reader); len(records) != 1 || records[0] != `{"confirmed":true}` {
				t.Fatal(records)
			}
			after, err := os.ReadFile(history)
			must(t, err)
			if (len(after) > len(before)) != (fault == "truncate during rollback") {
				t.Fatalf("unexpected physical history size: %d -> %d", len(before), len(after))
			}
			store.syncHistory = (*os.File).Sync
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
	log, err := store.OpenLog("history")
	must(t, err)
	appendRecord(t, log, `{"confirmed":true}`)
	fault := errors.New("disk fault")
	store.syncHistory = func(*os.File) error { return fault }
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
	store.syncHistory = (*os.File).Sync
	store.truncateHistory = (*os.File).Truncate
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"unsafe":true}`)}); result != Indeterminate || !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("append bypassed missing confirmed prefix: %v %v", result, err)
	}
	if _, err := os.Stat(path); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("append recreated history: %v", err)
	}
}
