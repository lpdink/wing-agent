package tools

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/webfetch"
)

func TestWebFetch(t *testing.T) {
	s := builtinsForTest(t, "WebFetch")
	for _, args := range []string{`{}`, `{"url":"file:///path"}`, `{"url":"https://public.example/","limit":0}`, `{"url":"https://public.example/","offset":-1}`, `{"url":"http://127.0.0.1/"}`, `{"url":"https://public.example/","headers":{}}`} {
		if r := execute(t, s, Invocation{}, "WebFetch", args); r.Success {
			t.Error(args)
		}
	}
	proxy := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { fmt.Fprint(w, "<title>Page</title><p>中文 test</p>") }))
	defer proxy.Close()
	t.Setenv("HTTP_PROXY", proxy.URL)
	t.Setenv("NO_PROXY", "localhost")
	t.Setenv("REQUEST_METHOD", "")
	r := execute(t, s, Invocation{}, "WebFetch", `{"url":"http://public.example/"}`)
	if !r.Success || !strings.HasSuffix(r.Content, "Page]\n中文 test") {
		t.Fatalf("%+v", r)
	}
}
func TestWebPageContinuation(t *testing.T) {
	limits := &Truncation{TempDir: t.TempDir(), MaxLength: 1000}
	doc := webfetch.Document{URL: "https://public.example", Markdown: "中文📖\n\nhello\nworld"}
	out, err := webPage(doc, 0, 6, limits)
	if err != nil || !strings.HasSuffix(out.Content, "\n中文📖\n\n") || !strings.Contains(out.Content, "next offset 5") {
		t.Fatal(out, err)
	}
	files, _ := filepath.Glob(filepath.Join(limits.TempDir, "wing_truncated_*"))
	if len(files) != 1 {
		t.Fatal(files)
	}
	saved, err := os.ReadFile(files[0])
	if err != nil || string(saved) != doc.Markdown || !strings.Contains(out.Content, files[0]) {
		t.Fatal(out, err)
	}
	tail, err := webPage(doc, 5, 20, limits)
	if err != nil || !strings.HasSuffix(tail.Content, "\nhello\nworld") || strings.Contains(tail.Content, "next offset") {
		t.Fatal(tail, err)
	}
	if _, err := webPage(doc, 1000, 2, limits); err == nil {
		t.Fatal("offset accepted")
	}
}
