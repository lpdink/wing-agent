package tools

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestOmittedTextCannotDeleteFileContents(t *testing.T) {
	s := builtinsForTest(t, "Edit", "Write", "Read", "Grep")
	var diffs []Diff
	inv := Invocation{CWD: t.TempDir(), EmitDiff: func(d Diff) { diffs = append(diffs, d) }}
	path := filepath.Join(inv.CWD, "note")
	if err := os.WriteFile(path, []byte("draft\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if r := execute(t, s, inv, "Write", `{"path":"note"}`); r.Success || !strings.Contains(r.Content, "missing required argument: 'content'") {
		t.Fatalf("incomplete overwrite: %+v", r)
	}
	if r := execute(t, s, inv, "Edit", `{"path":"note","old_string":"draft\n"}`); r.Success || !strings.Contains(r.Content, "missing required argument: 'new_string'") {
		t.Fatalf("incomplete edit: %+v", r)
	}
	if data, err := os.ReadFile(path); err != nil || string(data) != "draft\n" || len(diffs) != 0 {
		t.Fatalf("incomplete calls: data=%q err=%v diffs=%v", data, err, diffs)
	}

	const remove = `{"path":"note","old_string":"draft\n","new_string":""}`
	if r := execute(t, s, inv, "Edit", remove); !r.Success || !strings.Contains(r.Content, "file: 1 → 0 lines") {
		t.Fatalf("explicit deletion: %+v", r)
	}
	if r := execute(t, s, inv, "Edit", remove); r.Success || r.Content != "edit: old_string not found (file is empty)" {
		t.Fatalf("stale edit: %+v", r)
	}
	if len(diffs) != 1 || diffs[0].OldText == nil || *diffs[0].OldText != "draft" || diffs[0].NewText != "" {
		t.Fatalf("deletion diffs: %+v", diffs)
	}
	if r := execute(t, s, inv, "Read", `{"path":"note"}`); !r.Success || !strings.HasSuffix(r.Content, " | empty | utf-8]") {
		t.Fatalf("after delete: %+v", r)
	}
	if r := execute(t, s, inv, "Grep", `{"path":"note","pattern":"draft"}`); !r.Success || r.Content != "grep: no matches found" {
		t.Fatalf("query after delete: %+v", r)
	}
}
