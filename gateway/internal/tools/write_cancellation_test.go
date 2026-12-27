package tools

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"testing/synctest"
	"time"
)

// Cancel at the commit boundary without relying on the speed of fsync.
type cancelStagedEdit struct {
	context.Context
	dir    string
	cancel context.CancelFunc
}

func (c cancelStagedEdit) Err() error {
	if files, err := os.ReadDir(c.dir); err == nil && len(files) > 1 {
		c.cancel()
	}
	return c.Context.Err()
}

func TestCanceledStagedEditPreservesOriginalAndReleasesWriter(t *testing.T) {
	s := builtinsForTest(t, "Edit")
	var diffs []Diff
	inv := Invocation{CWD: t.TempDir(), EmitDiff: func(d Diff) { diffs = append(diffs, d) }}
	path := filepath.Join(inv.CWD, "config")
	if err := os.WriteFile(path, []byte("old\r\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	original, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	const args = `{"path":"config","old_string":"old","new_string":"new"}`
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	_, err = s.Execute(cancelStagedEdit{ctx, inv.CWD, cancel}, inv, Call{Name: "Edit", Arguments: json.RawMessage(args)})
	if !errors.Is(err, context.Canceled) || len(diffs) != 0 {
		t.Fatalf("canceled edit: %v, diffs=%v", err, diffs)
	}
	if files, err := os.ReadDir(inv.CWD); err != nil || len(files) != 1 {
		t.Fatalf("staged files: %v %v", files, err)
	}
	if info, err := os.Stat(path); err != nil || !os.SameFile(original, info) {
		t.Fatalf("target changed: %v %v", info, err)
	}
	if data, err := os.ReadFile(path); err != nil || string(data) != "old\r\n" {
		t.Fatalf("source = %q, %v", data, err)
	}
	retry, stop := context.WithTimeout(t.Context(), 3*time.Second)
	defer stop()
	r, err := s.Execute(retry, inv, Call{Name: "Edit", Arguments: json.RawMessage(args)})
	if err != nil || !r.Success || len(diffs) != 1 || diffs[0].NewText != "new" {
		t.Fatalf("retry: %+v, %v, diffs=%v", r, err, diffs)
	}
	if data, err := os.ReadFile(path); err != nil || string(data) != "new\n" {
		t.Fatalf("edited = %q, %v", data, err)
	}
}

func TestCanceledQueuedWritersReturnBeforeLockOwnerReleases(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		registry := NewRegistry()
		if err := InstallBuiltins(registry); err != nil {
			t.Fatal(err)
		}
		bindings, _ := registry.ResolveRefs([]string{"Write", "Edit"})
		s, err := Bind(bindings)
		if err != nil {
			t.Fatal(err)
		}
		release, err := registry.builtins.lockFiles(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		defer release()
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		inv := Invocation{CWD: t.TempDir(), EmitDiff: func(d Diff) { t.Errorf("unexpected diff: %+v", d) }}
		done := make(chan error, 2)
		for _, call := range []Call{
			{Name: "Write", Arguments: json.RawMessage(`{"path":"note","content":"text"}`)},
			{Name: "Edit", Arguments: json.RawMessage(`{"path":"note","old_string":"text","new_string":"changed"}`)},
		} {
			go func() {
				_, err := s.Execute(ctx, inv, call)
				done <- err
			}()
		}
		synctest.Wait()
		if len(done) != 0 {
			t.Fatal("writer did not wait for lock")
		}
		cancel()
		for range 2 {
			if err := readChannel(t, done); !errors.Is(err, context.Canceled) {
				t.Fatalf("queued operation: %v", err)
			}
		}
		if _, err := os.Stat(filepath.Join(inv.CWD, "note")); !os.IsNotExist(err) {
			t.Fatalf("canceled write created file: %v", err)
		}
	})
}

func TestWriteAndEditRejectCircularAliasesWithoutReplacingLinks(t *testing.T) {
	s := builtinsForTest(t, "Write", "Edit")
	var diffs []Diff
	inv := Invocation{CWD: t.TempDir(), EmitDiff: func(d Diff) { diffs = append(diffs, d) }}
	links := map[string]string{"active": "current", "current": "active"}
	for name, target := range links {
		if err := os.Symlink(target, filepath.Join(inv.CWD, name)); err != nil {
			t.Fatal(err)
		}
	}
	const write = `{"path":"active","content":"new"}`
	const edit = `{"path":"current","old_string":"old","new_string":"edited"}`
	for name, args := range map[string]string{"Write": write, "Edit": edit} {
		r := execute(t, s, inv, name, args)
		if r.Success || !strings.Contains(r.Content, syscall.ELOOP.Error()) || len(diffs) != 0 {
			t.Fatalf("%s: %+v, diffs=%v", name, r, diffs)
		}
	}
	for name, target := range links {
		if actual, err := os.Readlink(filepath.Join(inv.CWD, name)); err != nil || actual != target {
			t.Fatalf("%s points to %q, %v", name, actual, err)
		}
	}
}
