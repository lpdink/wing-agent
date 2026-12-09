package tools

import (
	"context"
	"encoding/binary"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"syscall"
	"testing"
	"time"
)

func builtinsForTest(t *testing.T, refs ...string) Snapshot {
	t.Helper()
	registry := NewRegistry()
	if err := InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	bindings, missing := registry.ResolveRefs(refs)
	if len(missing) != 0 {
		t.Fatalf("missing bindings: %v", missing)
	}
	snapshot, err := Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	return snapshot
}

func execute(t *testing.T, snapshot Snapshot, inv Invocation, name, raw string) Result {
	t.Helper()
	result, err := snapshot.Execute(t.Context(), inv, Call{Name: name, Arguments: json.RawMessage(raw)})
	if err != nil {
		t.Fatal(err)
	}
	return result
}

func TestBuiltinDeclarationsAndResultBoundary(t *testing.T) {
	refs := []string{"Write", "Bash", "AskUserQuestion", "Edit", "Glob", "Grep", "Read", "ReadImage", "TodoWrite"}
	s := builtinsForTest(t, refs...)
	if !reflect.DeepEqual(s.Refs(), refs) {
		t.Fatalf("refs %v", s.Refs())
	}
	decls := s.Declarations()
	for i, name := range slices.Sorted(slices.Values(refs)) {
		if decls[i].Name != name || !json.Valid(decls[i].Parameters) || decls[i].Description == "" {
			t.Fatalf("declarations %+v", decls)
		}
	}
	const bashSchema = `{"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"integer","default":30},"description":{"type":"string","description":"简要说明本次工具调用的目的，控制在20个字以内","default":""}},"required":["command"]}`
	if string(decls[1].Parameters) != bashSchema {
		t.Fatalf("Bash schema: %s", decls[1].Parameters)
	}
	decls[1].Parameters[0] = '['
	if string(s.Declarations()[1].Parameters) != bashSchema {
		t.Fatal("snapshot was mutable from Provider")
	}
	switch result := execute(t, s, Invocation{}, "Absent", `{}`); {
	case result.Success || result.DurationMS != nil || result.Content != "Error: unknown tool: Absent, or you don't have permission to use it.":
		t.Fatalf("unknown result %+v", result)
	}
	bad := execute(t, s, Invocation{}, "Read", `["not an object"]`)
	if bad.Success || bad.DurationMS != nil || !strings.Contains(bad.Content, "was NOT executed") {
		t.Fatalf("bad args result %+v", bad)
	}
	broken := execute(t, s, Invocation{}, "Read", `{"path":"file","limit":"abc"}`)
	if broken.Success || broken.DurationMS == nil || !strings.HasPrefix(broken.Content, "Error executing tool 'Read': ") {
		t.Fatalf("invalid limit result %+v", broken)
	}
}

func TestBuiltinFilesystemDiffsAndModes(t *testing.T) {
	s := builtinsForTest(t, "Read", "Write", "Edit")
	root := t.TempDir()
	var diffs []Diff
	inv := Invocation{SessionID: "session", CallID: "file", CWD: root, EmitDiff: func(d Diff) { diffs = append(diffs, d) }}
	path := filepath.Join(root, "note")
	if err := os.Symlink("note", filepath.Join(root, "alias")); err != nil {
		t.Fatal(err)
	}
	created := execute(t, s, inv, "Write", `{"path":"alias","content":"a\nb\nc\nd e\ne\nf\ng e\nh\n"}`)
	if !created.Success || len(diffs) != 1 || diffs[0].OldText != nil || diffs[0].OldStartLine != 1 {
		t.Fatalf("create %+v, diff %+v", created, diffs)
	}
	if err := os.Chmod(path, 0o751); err != nil {
		t.Fatal(err)
	}
	updated := execute(t, s, inv, "Edit", `{"path":"alias","old_string":" e","new_string":" X\nY","replace_all":true}`)
	if !updated.Success || updated.Content != "edit: ok (2 replacements)\n  file: 8 → 10 lines" {
		t.Fatalf("edit %+v", updated)
	}
	if len(diffs) != 3 || diffs[1].CallID != "file" || diffs[2].OldStartLine != 4 || diffs[2].NewStartLine != 5 || diffs[2].OldText == nil || *diffs[2].OldText != "d e\ne\nf\ng e\nh" {
		t.Fatalf("edit diffs %+v", diffs)
	}
	if info, err := os.Stat(path); err != nil || info.Mode().Perm() != 0o751 {
		t.Fatalf("mode after edit: %v, %v", info, err)
	}
	if _, err := os.Readlink(filepath.Join(root, "alias")); err != nil {
		t.Fatal(err)
	}
	read := execute(t, s, inv, "Read", `{"path":"alias","offset":-2,"line_numbers":true}`)
	if !read.Success || !strings.HasSuffix(read.Content, "\n9→Y\n10→h") {
		t.Fatalf("read %+v", read)
	}
}

func TestReadImageVisionAndStoredContent(t *testing.T) {
	s := builtinsForTest(t, "ReadImage")
	inv := Invocation{CWD: t.TempDir(), Model: "plain: model"}
	denied := execute(t, s, inv, "ReadImage", `{"path":"missing"}`)
	if denied.Success || !strings.Contains(denied.Content, "No file was read.") || !strings.Contains(denied.Content, `- name: "plain: model"`) {
		t.Fatalf("vision gate %+v", denied)
	}
	png := make([]byte, 24)
	copy(png, pngSignature)
	copy(png[12:], "IHDR")
	binary.BigEndian.PutUint32(png[16:], 123)
	binary.BigEndian.PutUint32(png[20:], 45)
	if err := os.WriteFile(filepath.Join(inv.CWD, "image.bin"), png, 0o600); err != nil {
		t.Fatal(err)
	}
	var data []byte
	var id string
	inv.Vision = true
	inv.Media = mediaFunc(func(_ context.Context, key string, contents []byte) error {
		id, data = key, slices.Clone(contents)
		return nil
	})
	attached := execute(t, s, inv, "ReadImage", `{"path":"image.bin"}`)
	if !attached.Success || len(attached.Media) != 1 || attached.Media[0].MIME != "image/png" || attached.Media[0].ID != id || len(id) != 64 || !slices.Equal(png, data) || !strings.Contains(attached.Content, "png 123x45 | 24 bytes") {
		t.Fatalf("image result %+v; bytes=%x", attached, data)
	}
}

type mediaFunc func(context.Context, string, []byte) error

func (f mediaFunc) WriteMedia(ctx context.Context, id string, data []byte) error {
	return f(ctx, id, data)
}

func TestBuiltinSearchAndTodo(t *testing.T) {
	s := builtinsForTest(t, "Glob", "Grep", "TodoWrite")
	inv := Invocation{CWD: t.TempDir(), SessionID: "a"}
	if _, err := exec.LookPath("rg"); err == nil {
		if err := os.WriteFile(filepath.Join(inv.CWD, "a.txt"), []byte("hello\nWorld!\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		for _, test := range []struct{ name, args, want string }{
			{"Glob", `{"pattern":"*.txt"}`, "a.txt"},
			{"Grep", `{"pattern":"world","path":"a.txt","i":true,"output_mode":"content"}`, "a.txt:2:World!"},
			{"Grep", `{"pattern":"world","path":"a.txt","i":true,"output_mode":"count"}`, "a.txt: 1"},
		} {
			result := execute(t, s, inv, test.name, test.args)
			if !result.Success || result.Content != test.want {
				t.Fatalf("%s: %+v", test.name, result)
			}
		}
	} else {
		t.Log("ripgrep unavailable; search assertions require rg")
	}
	started := execute(t, s, inv, "TodoWrite", `{"todos":[{"content":"one","status":"in_progress"},{"content":"two","status":"in_progress"},{"content":"three","status":"pending"}]}`)
	if !started.Success || !strings.Contains(started.Content, "Currently two") || !strings.Contains(started.Content, "Downgraded to pending: ['one']") {
		t.Fatalf("started %+v", started)
	}
	const done = `{"todos":[{"content":"one","status":"completed"},{"content":"two","status":"completed"},{"content":"three","status":"completed"}]}`
	other := inv
	other.SessionID = "b"
	for i, call := range []Invocation{other, inv, inv} {
		result := execute(t, s, call, "TodoWrite", done)
		if !result.Success || !strings.HasPrefix(result.Content, "All todos completed.") || strings.Contains(result.Content, "marked 3 tasks") != (i == 1) {
			t.Fatalf("done %d: %+v", i, result)
		}
	}
}

func TestTruncatePersistsFullUnicodeText(t *testing.T) {
	root := t.TempDir()
	const original = "甲乙丙丁hello甲"
	text := Truncate(original, root, 4, 1)
	entries, err := os.ReadDir(root)
	if err != nil || len(entries) != 1 {
		t.Fatalf("full output entry: %v %v", entries, err)
	}
	path := filepath.Join(root, entries[0].Name())
	data, err := os.ReadFile(path)
	if err != nil || string(data) != original || !strings.HasPrefix(text, "甲\n... [truncated, original length: 10 chars,") || !strings.Contains(text, path) || !strings.HasSuffix(text, "\n甲") {
		t.Fatalf("truncate %q, bytes %q, error %v", text, data, err)
	}
}

func TestCanceledFIFOReadAndWrite(t *testing.T) {
	s := builtinsForTest(t, "Read", "Write")
	root := t.TempDir()
	if err := syscall.Mkfifo(filepath.Join(root, "pipe"), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, call := range []Call{{Name: "Read", Arguments: json.RawMessage(`{"path":"pipe"}`)}, {Name: "Write", Arguments: json.RawMessage(`{"path":"pipe","content":"payload"}`)}} {
		ctx, cancel := context.WithTimeout(t.Context(), 35*time.Millisecond)
		_, err := s.Execute(ctx, Invocation{CWD: root}, call)
		cancel()
		if err != context.DeadlineExceeded {
			t.Fatalf("%s: cancellation = %v", call.Name, err)
		}
	}
}
