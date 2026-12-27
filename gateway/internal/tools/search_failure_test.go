package tools

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestSearchRejectsUnboundedRequestsAndResumesWithLimits(t *testing.T) {
	t.Setenv("RIPGREP_CONFIG_PATH", os.DevNull)
	s := builtinsForTest(t, "Grep")
	inv := Invocation{CWD: t.TempDir()}
	for name, content := range map[string]string{".ignore": "a:b.txt\n", "a:b.txt": "hit\r\ncontext\r\nHIT\r\n", "other.md": "hit"} {
		if err := os.WriteFile(filepath.Join(inv.CWD, name), []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	const query = `{"pattern":"hit","i":true,"glob":"*.txt","respect_gitignore":false,`
	for _, tc := range []struct {
		suffix  string
		success bool
		want    string
	}{
		{`"head_limit":null}`, false, "grep: head_limit must be an integer, got None"},
		{`"head_limit":"all"}`, false, "grep: head_limit must be an integer, got 'all'"},
		{`"head_limit":-1}`, true, "\n[... truncated at 0 results]"},
		{`"output_mode":"content","context":1,"head_limit":2}`, true, "a:b.txt:1:hit\na:b.txt-2-context\n[... truncated at 2 results]"},
		{`"output_mode":"count","head_limit":1}`, true, "a:b.txt: 2"},
	} {
		if r := execute(t, s, inv, "Grep", query+tc.suffix); r.Success != tc.success || r.Content != tc.want {
			t.Errorf("%s: %+v", tc.suffix, r)
		}
	}
}

func TestSearchStreamErrorsDoNotPublishPartialMatches(t *testing.T) {
	s := builtinsForTest(t, "Grep", "Glob")
	inv := Invocation{CWD: t.TempDir()}
	bin := t.TempDir()
	t.Setenv("PATH", bin)
	const args = `{"pattern":"match"}`
	if r := execute(t, s, inv, "Glob", args); r.Success || !strings.Contains(r.Content, "ripgrep (rg) not found") {
		t.Fatalf("missing rg: %+v", r)
	}
	// Simulate a faulty rg producing an oversized line, a long diagnostic, and a final line without LF.
	const script = `#!/bin/sh
printf './match\r\n'
case "$*" in
  *long-line*) printf '%01048577d' 0 ;;
  *diagnostic*) printf 'discard%070000dEND' 0 >&2; exit 2 ;;
  *) printf '\r\n./last' ;;
esac
`
	if err := os.WriteFile(filepath.Join(bin, "rg"), []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	if r := execute(t, s, inv, "Grep", `{"pattern":"long-line"}`); r.Success || r.Content != "ripgrep output line exceeded 1048576 bytes" {
		t.Fatalf("oversize: success=%t length=%d", r.Success, len(r.Content))
	}
	r := execute(t, s, inv, "Grep", `{"pattern":"diagnostic"}`)
	if r.Success || r.Content != "grep: error: "+strings.Repeat("0", rgStderrLimit-3)+"END" {
		t.Fatalf("diagnostic: success=%t length=%d", r.Success, len(r.Content))
	}
	if r := execute(t, s, inv, "Grep", args); !r.Success || r.Content != "match\nlast" {
		t.Fatalf("retry: %+v", r)
	}
}
