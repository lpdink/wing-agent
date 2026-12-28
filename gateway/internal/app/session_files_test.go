package app

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestUploadFileNameErrorDetails(t *testing.T) {
	var document map[string]any
	if err := json.Unmarshal([]byte(validDocument+"}"), &document); err != nil {
		t.Fatal(err)
	}
	config, issues := settings.Validate(document)
	if config == nil {
		t.Fatalf("invalid test configuration: %v", issues)
	}
	root := t.TempDir()
	store, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	currentConfig := func() *settings.Config { return config }
	service := session.NewService(t.Context(), session.Options{File: store, Config: currentConfig})
	defer service.Close(t.Context())
	id := "file-collision"
	if _, err := service.Create(t.Context(), session.CreateOptions{ID: &id}); err != nil {
		t.Fatal(err)
	}
	server := httpapi.New(httpapi.Options{SessionFiles: &sessionTransport{service: service, config: currentConfig}})
	post := func(name, data string) *httptest.ResponseRecorder {
		t.Helper()
		query := url.Values{"session_id": {id}, "name": {name}}
		response := httptest.NewRecorder()
		server.ServeHTTP(response, httptest.NewRequest(http.MethodPost, "/api/session/files?"+query.Encode(), strings.NewReader(data)))
		return response
	}
	assertBadRequest := func(response *httptest.ResponseRecorder, detail string) {
		t.Helper()
		var body httpapi.Error
		if err := json.Unmarshal(response.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		if response.Code != http.StatusBadRequest || body.Code != "bad_request" || body.Detail != detail {
			t.Errorf("got %d %s\nwant 400 bad_request, detail %q", response.Code, response.Body, detail)
		}
	}
	for _, tc := range []struct{ name, quoted string }{
		{"", `""`},
		{"../escape", `"../escape"`},
		{"a\x01b", `"a\x01b"`},
		{"a'\x01b", `"a'\x01b"`},
		{"a'\"\x01b", `"a'\"\x01b"`},
		{"a\\\t\n\r", `"a\\\t\n\r"`},
		{"a\u200b/\U000e0001b", `"a\u200b/\U000e0001b"`},
		{strings.Repeat("图", 43), `"` + strings.Repeat("图", 43) + `"`},
	} {
		response := post(tc.name, "invalid name")
		assertBadRequest(response, "invalid file name: "+tc.quoted+" (expect non-empty UTF-8 encodable name, ≤ 128 bytes, no path separator / '..' / control char / leading '.')")
	}
	files := filepath.Join(root, id, "files")
	if _, err := os.Stat(files); !os.IsNotExist(err) {
		t.Fatalf("file directory after rejecting invalid names: %v", err)
	}
	stem := strings.Repeat("图", 40) + "ab'c"
	name := stem + ".txt"
	for range 2 {
		if response := post(name, "original"); response.Code != http.StatusOK {
			t.Fatalf("upload or retry: %d %s", response.Code, response.Body)
		}
	}
	response := post(name, "changed!")
	detail := `file name too long to disambiguate: "` + name + `" is already taken by different bytes, and the suffixed name "` + stem + `-2.txt" exceeds the 128 byte limit`
	assertBadRequest(response, detail)
	entries, err := os.ReadDir(files)
	if err != nil || len(entries) != 1 || entries[0].Name() != name {
		t.Fatalf("uploaded files after rejection: %v, %v", entries, err)
	}
	if data, err := os.ReadFile(filepath.Join(files, name)); err != nil || string(data) != "original" {
		t.Fatalf("original upload: %q, %v", data, err)
	}
}
