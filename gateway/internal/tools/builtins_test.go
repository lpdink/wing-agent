package tools

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"image"
	"image/png"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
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
	const bashSchema = `{"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"integer","default":120},"description":{"type":"string","description":"简要说明本次工具调用的目的，控制在20个字以内","default":""}},"required":["command"]}`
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
	var imageBytes bytes.Buffer
	if err := png.Encode(&imageBytes, image.NewGray(image.Rect(0, 0, 123, 45))); err != nil {
		t.Fatal(err)
	}
	source := imageBytes.Bytes()
	if err := os.WriteFile(filepath.Join(inv.CWD, "image.bin"), source, 0o600); err != nil {
		t.Fatal(err)
	}
	var data []byte
	var id string
	inv.Vision = true
	inv.Images = ImageCodec{
		Inspect: func(data []byte) ImageHeader {
			img, err := png.DecodeConfig(bytes.NewReader(data))
			if err != nil {
				t.Fatal(err)
			}
			return ImageHeader{MIME: "image/png", Width: int64(img.Width), Height: int64(img.Height), ID: fmt.Sprintf("%x", sha256.Sum256(data))}
		},
		FormatSize: func(bytes int64) string { return fmt.Sprintf("%d bytes", bytes) },
		Envelope: func(_ string, ref conversation.MediaRef, _ int64) string {
			return fmt.Sprintf("png %dx%d | %d bytes", ref.Width, ref.Height, ref.Bytes)
		},
	}
	inv.Media = mediaFunc(func(_ context.Context, key string, contents []byte) error {
		id, data = key, slices.Clone(contents)
		return nil
	})
	inv.ImageMaxEdge = 122
	oversize := execute(t, s, inv, "ReadImage", `{"path":"image.bin"}`)
	if oversize.Success || id != "" || !strings.Contains(oversize.Content, "123x45 exceeds the 122 px long-edge limit") || !strings.Contains(oversize.Content, "sips -Z 122 ") {
		t.Fatalf("edge gate = %+v, stored=%q", oversize, id)
	}
	inv.ImageMaxEdge = 123
	attached := execute(t, s, inv, "ReadImage", `{"path":"image.bin"}`)
	if !attached.Success || len(attached.Media) != 1 || attached.Media[0].MIME != "image/png" || attached.Media[0].ID != id || len(id) != 64 || !slices.Equal(source, data) || attached.Content != fmt.Sprintf("png 123x45 | %d bytes", len(source)) {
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

func TestReadRefusesFIFOAndWriteCanBeCanceled(t *testing.T) {
	s := builtinsForTest(t, "Read", "Write")
	root := t.TempDir()
	if err := syscall.Mkfifo(filepath.Join(root, "pipe"), 0o600); err != nil {
		t.Fatal(err)
	}
	inv := Invocation{CWD: root}
	read := execute(t, s, inv, "Read", `{"path":"pipe"}`)
	if read.Success || !strings.HasSuffix(read.Content, ": Not a regular file") {
		t.Fatalf("Read: %+v", read)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 35*time.Millisecond)
	defer cancel()
	_, err := s.Execute(ctx, inv, Call{Name: "Write", Arguments: json.RawMessage(`{"path":"pipe","content":"payload"}`)})
	if err != context.DeadlineExceeded {
		t.Fatalf("Write: cancellation = %v", err)
	}
}

func TestBuiltinArgumentsUseExactKeysAndRejectNull(t *testing.T) {
	s := builtinsForTest(t, "Write", "Read")
	inv := Invocation{CWD: t.TempDir()}
	w := execute(t, s, inv, "Write", `{"path":"chosen","PATH":"unrecognized","content":"ok"}`)
	if !w.Success {
		t.Fatalf("write %+v", w)
	}
	if _, err := os.Stat(filepath.Join(inv.CWD, "unrecognized")); !os.IsNotExist(err) {
		t.Fatalf("unknown key selected another file: %v", err)
	}
	r := execute(t, s, inv, "Read", `{"path":"chosen","PATH":"unrecognized","LIMIT":1}`)
	if !r.Success || !strings.HasSuffix(r.Content, "\nok") {
		t.Fatalf("read %+v", r)
	}
	null := execute(t, s, inv, "Read", `{"path":"chosen","limit":null}`)
	if null.Success || !strings.Contains(null.Content, "invalid null argument: 'limit'") {
		t.Fatalf("null result %+v", null)
	}
}

func TestEditFollowsAliasAfterLockAcquisition(t *testing.T) {
	registry := NewRegistry()
	if err := InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	binding, _ := registry.Resolve("Edit")
	s, err := Bind([]Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	root := t.TempDir()
	for _, name := range []string{"first", "second"} {
		if err := os.WriteFile(filepath.Join(root, name), []byte(name+" contents"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	alias := filepath.Join(root, "alias")
	if err := os.Symlink("first", alias); err != nil {
		t.Fatal(err)
	}
	release, err := registry.builtins.lockFiles(t.Context())
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if release != nil {
			release()
		}
	}()

	results := make(chan Result, 1)
	begin := make(chan struct{})
	go func() {
		close(begin)
		result, _ := s.Execute(t.Context(), Invocation{CWD: root}, Call{Name: "Edit", Arguments: json.RawMessage(`{"path":"alias","old_string":"contents","new_string":"edited"}`)})
		results <- result
	}()
	<-begin
	if err := os.Symlink("second", filepath.Join(root, "replacement")); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(filepath.Join(root, "replacement"), alias); err != nil {
		t.Fatal(err)
	}
	release()
	release = nil
	if result := readChannel(t, results); !result.Success {
		t.Fatalf("edit %+v", result)
	}
	for name, want := range map[string]string{"first": "first contents", "second": "second edited"} {
		data, err := os.ReadFile(filepath.Join(root, name))
		if err != nil || string(data) != want {
			t.Fatalf("%s: %q, %v", name, data, err)
		}
	}
}

func TestConcurrentEditsWithCaseAliases(t *testing.T) {
	s := builtinsForTest(t, "Edit")
	root := t.TempDir()
	lower, upper := filepath.Join(root, "note"), filepath.Join(root, "NOTE")
	if err := os.WriteFile(lower, []byte("left right"), 0o600); err != nil {
		t.Fatal(err)
	}
	_, err := os.Stat(upper)
	insensitive := err == nil
	if !insensitive {
		if !os.IsNotExist(err) {
			t.Fatal(err)
		}
		if err := os.WriteFile(upper, []byte("left right"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	results := make(chan Result, 2)
	start := make(chan struct{})
	for _, raw := range []string{`{"path":"note","old_string":"left","new_string":"LEFT"}`, `{"path":"NOTE","old_string":"right","new_string":"RIGHT"}`} {
		go func() {
			<-start
			result, _ := s.Execute(t.Context(), Invocation{CWD: root}, Call{Name: "Edit", Arguments: json.RawMessage(raw)})
			results <- result
		}()
	}
	close(start)
	for range 2 {
		if result := readChannel(t, results); !result.Success {
			t.Fatalf("edit result %+v", result)
		}
	}
	wantLower, wantUpper := "LEFT right", "left RIGHT"
	if insensitive {
		wantLower, wantUpper = "LEFT RIGHT", "LEFT RIGHT"
	}
	for path, want := range map[string]string{lower: wantLower, upper: wantUpper} {
		data, err := os.ReadFile(path)
		if err != nil || string(data) != want {
			t.Fatalf("%s: %q, %v", path, data, err)
		}
	}
}

func TestFIFOEmptyAndNonemptyWriterClose(t *testing.T) {
	for _, want := range []string{"", "payload"} {
		path := filepath.Join(t.TempDir(), "pipe")
		if err := syscall.Mkfifo(path, 0o600); err != nil {
			t.Fatal(err)
		}
		reader, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NONBLOCK, 0)
		if err != nil {
			t.Fatal(err)
		}
		writer, err := os.OpenFile(path, os.O_WRONLY|syscall.O_NONBLOCK, 0)
		if err != nil {
			reader.Close()
			t.Fatal(err)
		}
		_, writeErr := writer.WriteString(want)
		_ = writer.Close()
		if writeErr != nil {
			reader.Close()
			t.Fatal(writeErr)
		}
		conn, err := reader.SyscallConn()
		if err != nil {
			reader.Close()
			t.Fatal(err)
		}
		ctx, cancel := context.WithTimeout(t.Context(), 250*time.Millisecond)
		data, err := io.ReadAll(fifoReader{ctx: ctx, conn: conn})
		cancel()
		_ = reader.Close()
		if err != nil || string(data) != want {
			t.Fatalf("want %q, got %q, %v", want, data, err)
		}
	}
}

func TestGrepSingleDashFilename(t *testing.T) {
	if _, err := exec.LookPath("rg"); err != nil {
		t.Skip("ripgrep unavailable")
	}
	s := builtinsForTest(t, "Grep")
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "-"), []byte("marker\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	for mode, want := range map[string]string{"files_with_matches": "-", "content": "-:1:marker", "count": "-: 1"} {
		result := execute(t, s, Invocation{CWD: root}, "Grep", fmt.Sprintf(`{"path":"-","pattern":"marker","output_mode":%q}`, mode))
		if !result.Success || result.Content != want {
			t.Fatalf("Grep %s: %+v", mode, result)
		}
	}
}

func TestForgetSessionClearsOnlyThatTodoList(t *testing.T) {
	r := NewRegistry()
	if err := InstallBuiltins(r); err != nil {
		t.Fatal(err)
	}
	binding, _ := r.Resolve("TodoWrite")
	s, err := Bind([]Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	const pending = `{"todos":[{"content":"one","status":"pending"},{"content":"two","status":"in_progress"},{"content":"three","status":"pending"}]}`
	const done = `{"todos":[{"content":"one","status":"completed"},{"content":"two","status":"completed"},{"content":"three","status":"completed"}]}`
	for _, session := range []string{"removed", "retained"} {
		if result := execute(t, s, Invocation{SessionID: session}, "TodoWrite", pending); !result.Success {
			t.Fatalf("start %+v", result)
		}
	}
	r.ForgetSession("removed")
	for _, session := range []string{"removed", "retained"} {
		result := execute(t, s, Invocation{SessionID: session}, "TodoWrite", done)
		if !result.Success || strings.Contains(result.Content, "marked 3 tasks") != (session == "retained") {
			t.Fatalf("%s: %+v", session, result)
		}
	}
}

func TestReadReportsOpenPermissionDenied(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("root can open a mode 000 file")
	}
	s := builtinsForTest(t, "Read")
	root := t.TempDir()
	path := filepath.Join(root, "locked.txt")
	if err := os.WriteFile(path, []byte("secret\n"), 0); err != nil {
		t.Fatal(err)
	}
	result := execute(t, s, Invocation{CWD: root}, "Read", `{"path":"locked.txt"}`)
	want := fmt.Sprintf("read_file: %s: [Errno %d] Permission denied: '%s'", path, syscall.EACCES, path)
	if result.Success || result.Content != want {
		t.Fatalf("read = %+v, want %q", result, want)
	}
}

func TestTodoRejectedBatchPreservesPendingWorkForRetry(t *testing.T) {
	s := builtinsForTest(t, "TodoWrite")
	inv := Invocation{SessionID: "retry"}
	const pending = `{"todos":[{"content":"one","status":"pending"},{"content":"two","status":"pending"},{"content":"three","status":"pending"}]}`
	if r := execute(t, s, inv, "TodoWrite", pending); !r.Success || !strings.Contains(r.Content, "Next task: one") {
		t.Fatalf("queue: %+v", r)
	}
	const bad = `{"todos":[{"content":" ","status":"pending"},{"content":"one","status":"done"}]}`
	r := execute(t, s, inv, "TodoWrite", bad)
	if r.Success || !strings.Contains(r.Content, "No valid todo items") || !strings.Contains(r.Content, "missing or empty") || !strings.Contains(r.Content, "invalid status 'done'") {
		t.Fatalf("invalid items: %+v", r)
	}
	const partial = `{"todos":[{"content":"one","status":"completed"},null]}`
	if r := execute(t, s, inv, "TodoWrite", partial); r.Success || !strings.Contains(r.Content, "item 1 must be an object") {
		t.Fatalf("malformed batch: %+v", r)
	}
	done := strings.ReplaceAll(pending, "pending", "completed")
	if r := execute(t, s, inv, "TodoWrite", done); !r.Success || !strings.Contains(r.Content, "marked 3 tasks") {
		t.Fatalf("retry lost pending items: %+v", r)
	}
}

func TestToolErrorKindPerCall(t *testing.T) {
	snapshot := builtinsForTest(t, "Read")
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "present"), []byte("ok"), 0600); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct{ name, args, kind string }{
		{"Read", `[1]`, "invalid_args"},
		{"Absent", `{}`, "unknown_tool"},
		{"Read", `{"path":"absent"}`, "error"},
		{"Read", `{}`, "exception"},
		{"Read", `{"path":"present"}`, ""},
	} {
		var kinds []string
		inv := Invocation{CWD: root, OnToolError: func(kind string) { kinds = append(kinds, kind) }}
		result := execute(t, snapshot, inv, tc.name, tc.args)
		if tc.kind == "" {
			if !result.Success || len(kinds) != 0 {
				t.Errorf("success: %+v errors=%v", result, kinds)
			}
		} else if result.Success || !slices.Equal(kinds, []string{tc.kind}) {
			t.Errorf("%s(%s): success=%v errors=%v, want %s", tc.name, tc.args, result.Success, kinds, tc.kind)
		}
	}
}
