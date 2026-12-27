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

// replaceText currently polls after Sync and Close, before Rename. Inject on
// either kind of context check while the complete replacement is still staged.
type cancelStagedEdit struct {
	context.Context
	poll func(string)
}

func (c cancelStagedEdit) Done() <-chan struct{} {
	c.poll("Done")
	return c.Context.Done()
}

func (c cancelStagedEdit) Err() error {
	c.poll("Err")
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
	poll := func(method string) {
		if ctx.Err() != nil {
			return
		}
		files, err := os.ReadDir(inv.CWD)
		if err != nil {
			t.Fatal(err)
		}
		for _, file := range files {
			if !strings.HasPrefix(file.Name(), "config.tmp.") {
				continue
			}
			data, err := os.ReadFile(filepath.Join(inv.CWD, file.Name()))
			if err != nil {
				t.Fatal(err)
			}
			if string(data) == "new\n" {
				t.Logf("canceling on ctx.%s before rename of %s", method, file.Name())
				cancel()
			}
		}
	}
	_, err = s.Execute(cancelStagedEdit{ctx, poll}, inv, Call{Name: "Edit", Arguments: json.RawMessage(args)})
	if ctx.Err() == nil {
		t.Fatalf("replaceText did not poll Err or Done with config.tmp.* fully written before rename: err=%v, diffs=%v", err, diffs)
	}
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
