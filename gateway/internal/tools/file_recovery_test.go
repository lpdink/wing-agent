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
	"time"
)

func TestFailedEditsPreserveAliasAndOnlyCommittedChangesEmitDiffs(t *testing.T) {
	s := builtinsForTest(t, "Edit", "Write")
	var diffs []Diff
	inv := Invocation{CWD: t.TempDir(), EmitDiff: func(d Diff) { diffs = append(diffs, d) }}
	alias := filepath.Join(inv.CWD, "alias")
	target := filepath.Join(inv.CWD, "missing", "text")
	if err := os.Symlink(target, alias); err != nil {
		t.Fatal(err)
	}
	const edit = `{"path":"alias","old_string":"old","new_string":"new"}`
	if r := execute(t, s, inv, "Edit", edit); r.Success || !strings.Contains(r.Content, "No such file") {
		t.Fatalf("dangling edit: %+v", r)
	}
	if r := execute(t, s, inv, "Write", `{"path":"alias","content":"old"}`); r.Success || !strings.Contains(r.Content, "No such file") {
		t.Fatalf("dangling write: %+v", r)
	}
	if err := os.Mkdir(filepath.Dir(target), 0o700); err != nil {
		t.Fatal(err)
	}
	const original = "old\r\nmiddle\r\nold"
	if err := os.WriteFile(target, []byte(original), 0o600); err != nil {
		t.Fatal(err)
	}
	if r := execute(t, s, inv, "Edit", edit); r.Success || !strings.Contains(r.Content, "ambiguous (2 matches) at lines: 1, 3") {
		t.Fatalf("ambiguous: %+v", r)
	}
	if r := execute(t, s, inv, "Edit", `{"path":"alias","old_string":"absent","new_string":"x"}`); r.Success || !strings.HasSuffix(r.Content, "file starts with:\nold\nmiddle\nold") {
		t.Fatalf("missing: %+v", r)
	}
	if data, err := os.ReadFile(target); err != nil || string(data) != original || len(diffs) != 0 {
		t.Fatalf("failed edit: %q %v diffs=%v", data, err, diffs)
	}
	r := execute(t, s, inv, "Write", `{"path":"alias","content":"old"}`)
	if !r.Success || len(diffs) != 1 || diffs[0].OldText == nil || *diffs[0].OldText != "old\nmiddle\nold" {
		t.Fatalf("overwrite: %+v diffs=%v", r, diffs)
	}
	if r := execute(t, s, inv, "Edit", edit); !r.Success || len(diffs) != 2 || diffs[1].NewText != "new" || diffs[1].Path != alias {
		t.Fatalf("retry: %+v diffs=%v", r, diffs)
	}
	if data, err := os.ReadFile(target); err != nil || string(data) != "new" {
		t.Fatalf("target: %q %v", data, err)
	}
	if link, err := os.Readlink(alias); err != nil || link != target {
		t.Fatalf("alias: %q %v", link, err)
	}
}

func TestPendingFIFOEditReleasesFileLockAndCanBeCanceled(t *testing.T) {
	s := builtinsForTest(t, "Edit", "Write")
	inv := Invocation{CWD: t.TempDir()}
	path := filepath.Join(inv.CWD, "pipe")
	if err := syscall.Mkfifo(path, 0o600); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	done := make(chan error, 1)
	go func() {
		_, err := s.Execute(ctx, inv, Call{Name: "Edit", Arguments: json.RawMessage(`{"path":"pipe","old_string":"x","new_string":"y"}`)})
		done <- err
	}()
	// A nonblocking writer can open only after Edit has started reading the FIFO.
	tick := time.NewTicker(5 * time.Millisecond)
	defer tick.Stop()
	for {
		writer, err := os.OpenFile(path, os.O_WRONLY|syscall.O_NONBLOCK, 0)
		if err == nil {
			defer writer.Close()
			break
		}
		if !errors.Is(err, syscall.ENXIO) {
			t.Fatal(err)
		}
		select {
		case <-tick.C:
		case err := <-done:
			t.Fatalf("edit exited before peer: %v", err)
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		}
	}
	if r := execute(t, s, inv, "Write", `{"path":"note","content":"free"}`); !r.Success {
		t.Fatalf("unrelated write: %+v", r)
	}
	cancel()
	if err := readChannel(t, done); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancel edit: %v", err)
	}
	reader, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NONBLOCK, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	if r := execute(t, s, inv, "Write", `{"path":"pipe","content":"payload"}`); !r.Success {
		t.Fatalf("FIFO write: %+v", r)
	}
	var buf [16]byte
	if n, err := syscall.Read(int(reader.Fd()), buf[:]); err != nil || n != len("payload") || string(buf[:n]) != "payload" {
		t.Fatalf("pipe: %q %v", buf, err)
	}
}

func TestBinaryEditFailureLeavesSourceIntactUntilExplicitOverwrite(t *testing.T) {
	s := builtinsForTest(t, "Edit", "Read", "Write")
	inv := Invocation{CWD: t.TempDir()}
	path := filepath.Join(inv.CWD, "bad.bin")
	const raw = "needle\x00\xff"
	if err := os.WriteFile(path, []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}
	if r := execute(t, s, inv, "Read", `{"path":"bad.bin"}`); r.Success || !strings.HasSuffix(r.Content, "Binary file (application/octet-stream)") {
		t.Fatalf("binary read: %+v", r)
	}
	if r := execute(t, s, inv, "Edit", `{"path":"bad.bin","old_string":"needle","new_string":"x"}`); r.Success || !strings.Contains(r.Content, "not valid UTF-8") {
		t.Fatalf("edit: %+v", r)
	}
	if data, err := os.ReadFile(path); err != nil || string(data) != raw {
		t.Fatalf("failed edit changed file: %q, %v", data, err)
	}
	var diffs []Diff
	inv.EmitDiff = func(diff Diff) { diffs = append(diffs, diff) }
	r := execute(t, s, inv, "Write", `{"path":"bad.bin","content":"first\nsecond\nlast"}`)
	if !r.Success || len(diffs) != 1 || diffs[0].OldText != nil || diffs[0].NewText != "first\nsecond\nlast" {
		t.Fatalf("overwrite: %+v diffs=%v", r, diffs)
	}
	r = execute(t, s, inv, "Read", `{"path":"bad.bin","offset":-2,"limit":1,"line_numbers":true}`)
	if !r.Success || !strings.HasSuffix(r.Content, "\n2→second\n[... 1 more lines]") {
		t.Fatalf("read after overwrite: %+v", r)
	}
}
