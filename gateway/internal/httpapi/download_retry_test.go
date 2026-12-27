package httpapi

import (
	"encoding/json"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/workspace"
)

func TestWorkspaceRetryKeepsLiteralPercentAndDecodedFilename(t *testing.T) {
	base := t.TempDir()
	path := filepath.Join(base, "75% ready 图.txt")
	s := New(Options{})
	t.Cleanup(s.Close)
	// The filename contains a literal percent next to form-encoded spaces and Unicode.
	query := "?path=" + url.QueryEscape(base+"/") + "75%+ready+%E5%9B%BE.txt"
	get := func(route string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		s.ServeHTTP(w, httptest.NewRequest("GET", "/api/workspace/"+route+query, nil))
		return w
	}
	unavailable := get("stat")
	if unavailable.Code != 404 || !strings.Contains(unavailable.Body.String(), filepath.Base(path)) {
		t.Fatalf("missing file: %d %s", unavailable.Code, unavailable.Body)
	}
	if err := os.WriteFile(path, []byte("ready"), 0o600); err != nil {
		t.Fatal(err)
	}
	stat := get("stat")
	var entry workspace.Entry
	if stat.Code != 200 || json.Unmarshal(stat.Body.Bytes(), &entry) != nil || entry.Path != path {
		t.Fatalf("retry stat: %d %s", stat.Code, stat.Body)
	}
	read := get("read")
	headers := read.Result().Header
	if read.Code != 200 || read.Body.String() != "ready" ||
		headers.Get("Content-Disposition") != "inline; filename*=utf-8''75%25%20ready%20%E5%9B%BE.txt" {
		t.Fatalf("retry content: %d %v %s", read.Code, headers, read.Body)
	}
}
