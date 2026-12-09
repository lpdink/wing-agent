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
	"syscall"
	"testing"
)

const appendCrashID = "append-crash"

func TestFileAppendCrashRecovery(t *testing.T) {
	for _, tc := range []struct {
		phase                      string
		first, physical, committed bool
	}{
		{"intent-synced", false, false, false},
		{"history-synced", false, true, false},
		{"failed-fsync-and-rollback", false, true, false},
		{"acknowledged", false, true, true},
		{"completion-sync-retry-and-unlink-fault", false, true, true},
		{"completion-sync-uncertain", false, true, true},
		{"first-staged", true, false, false},
		{"first-renamed", true, true, false},
		{"first-acknowledged", true, true, true},
	} {
		t.Run(tc.phase, func(t *testing.T) {
			store := openFileStore(t)
			var expected []string
			if !tc.first {
				log, err := store.OpenLog(appendCrashID)
				must(t, err)
				appendRecord(t, log, oldRecord)
				log.Seal()
				expected = append(expected, oldRecord)
			}
			child := exec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestFileAppendCrashWorker$")
			child.Env = append(os.Environ(), "WING_APPEND_TEST_ROOT="+store.root, "WING_APPEND_TEST_PHASE="+tc.phase)
			output, err := child.CombinedOutput()
			var killed *exec.ExitError
			if !errors.As(err, &killed) || killed.ProcessState.Sys().(syscall.WaitStatus).Signal() != syscall.SIGKILL {
				t.Fatalf("child did not reach its SIGKILL fence: %v\n%s", err, output)
			}
			dir := filepath.Join(store.root, appendCrashID)
			physical, err := os.ReadFile(filepath.Join(dir, historyFile))
			if err != nil && !errors.Is(err, fs.ErrNotExist) {
				t.Fatal(err)
			}
			if strings.Contains(string(physical), newRecord) != tc.physical {
				t.Fatalf("unexpected physical append state: %s", physical)
			}
			if tc.committed {
				expected = append(expected, newRecord)
			}
			fresh, err := NewFile(store.root)
			must(t, err)
			log, err := fresh.OpenLog(appendCrashID)
			must(t, err)
			if actual := readRecords(t, log); !slices.Equal(actual, expected) {
				t.Fatalf("cold history=%v, want %v", actual, expected)
			}
			if tc.first {
				listed, err := fresh.IsListedSession(appendCrashID)
				must(t, err)
				if listed != tc.committed {
					t.Fatalf("first history listed=%v", listed)
				}
				rows, err := fresh.ListSummaries()
				must(t, err)
				if (len(rows) > 0) != tc.committed {
					t.Fatalf("first history summaries=%+v", rows)
				}
			}
			appendRecord(t, log, laterRecord)
			if actual := readRecords(t, log); !slices.Equal(actual, append(expected, laterRecord)) {
				t.Fatalf("history after retry=%v", actual)
			}
			pending, err := fresh.RequiresRecovery(appendCrashID)
			must(t, err)
			if pending {
				t.Fatal("recovered append still has an active intent")
			}
		})
	}
}

func TestFileAppendCrashWorker(t *testing.T) {
	root := os.Getenv("WING_APPEND_TEST_ROOT")
	if root == "" {
		return
	}
	phase := os.Getenv("WING_APPEND_TEST_PHASE")
	store, err := NewFile(root)
	must(t, err)
	path := filepath.Join(root, appendCrashID, historyFile)
	fault := errors.New("test filesystem fault")
	kill := func() {
		must(t, syscall.Kill(os.Getpid(), syscall.SIGKILL))
		select {}
	}
	attempts := 0
	switch phase {
	case "intent-synced":
		store.writeHistory = func(*os.File, []byte) (int, error) { kill(); return 0, nil }
	case "history-synced", "first-staged":
		store.syncHistory = func(file *os.File) error { must(t, file.Sync()); kill(); return nil }
	case "first-renamed":
		store.syncAppendIntent = func(file *os.File) error {
			if data, err := os.ReadFile(path); err == nil && strings.Contains(string(data), newRecord) {
				kill()
			}
			return file.Sync()
		}
	case "failed-fsync-and-rollback":
		store.syncHistory = func(*os.File) error { return fault }
		store.truncateHistory = func(*os.File, int64) error { return fault }
	case "completion-sync-retry-and-unlink-fault", "completion-sync-uncertain":
		store.syncAppendDir = func(dir string) error {
			state, err := liveAppendIntent(dir)
			if err != nil {
				return err
			}
			if state != nil && state.Confirmed {
				attempts++
				if attempts == 1 || phase == "completion-sync-uncertain" {
					return fault
				}
			}
			return syncDirectory(dir)
		}
		store.unlinkAppendIntent = func(string) error { return fs.ErrPermission }
	}
	log, err := store.OpenLog(appendCrashID)
	must(t, err)
	outcome, err := log.AppendBatch([]json.RawMessage{json.RawMessage(newRecord)})
	switch phase {
	case "failed-fsync-and-rollback", "completion-sync-uncertain":
		if outcome != Indeterminate || !errors.Is(err, fault) || !slices.Equal(readRecords(t, log), []string{oldRecord}) {
			t.Fatalf("unconfirmed append=%v, %v", outcome, err)
		}
	case "completion-sync-retry-and-unlink-fault":
		if outcome != Committed || err != nil || attempts != 2 {
			t.Fatalf("append with cleanup fault=%v, %v, attempts %d", outcome, err, attempts)
		}
		state, err := liveAppendIntent(filepath.Dir(path))
		must(t, err)
		if state == nil || !state.Confirmed {
			t.Fatalf("residual append witness=%+v", state)
		}
	case "acknowledged", "first-acknowledged":
		if outcome != Committed || err != nil {
			t.Fatalf("append=%v, %v", outcome, err)
		}
	default:
		t.Fatalf("did not reach child crash point: %s", phase)
	}
	kill()
}

func TestBindingClearsConfirmedAppendBoundaryBeforeAddingHistory(t *testing.T) {
	store := openFileStore(t)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	appendRecord(t, log, oldRecord)
	fault := errors.New("test history fault")
	store.syncHistory = func(*os.File) error { return fault }
	store.truncateHistory = func(*os.File, int64) error { return fault }
	if outcome, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"faulted":true}`)}); outcome != Indeterminate || !errors.Is(err, fault) {
		t.Fatalf("expected unconfirmed append: %v, %v", outcome, err)
	}
	fresh, err := NewFile(store.root)
	must(t, err)
	log, err = fresh.OpenLog(bindingTestID)
	must(t, err)
	fresh.unlinkAppendIntent = func(string) error { return fs.ErrPermission }
	if outcome, err := commitTestBinding(log, bindingMetadata(), newRecord); outcome != Indeterminate || !errors.Is(err, fs.ErrPermission) {
		t.Fatalf("binding bypassed pending recovery: %v, %v", outcome, err)
	}
	requireBinding(t, fresh, log, []string{"Read"}, oldRecord)
	fresh.unlinkAppendIntent = syscall.Unlink
	if outcome, err := commitTestBinding(log, bindingMetadata(), newRecord); outcome != Committed || err != nil {
		t.Fatalf("binding retry failure: %v, %v", outcome, err)
	}
	requireBinding(t, fresh, log, []string{}, oldRecord, newRecord)
}
