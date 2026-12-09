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

func TestUploadFileRejectsCollisionThatExceedsNameLimit(t *testing.T) {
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
	name := strings.Repeat("n", 124) + ".txt"
	query := url.Values{"session_id": {id}, "name": {name}}
	post := func(data string) *httptest.ResponseRecorder {
		t.Helper()
		response := httptest.NewRecorder()
		server.ServeHTTP(response, httptest.NewRequest(http.MethodPost, "/api/session/files?"+query.Encode(), strings.NewReader(data)))
		return response
	}
	for range 2 {
		if response := post("original"); response.Code != http.StatusOK {
			t.Fatalf("upload or retry: %d %s", response.Code, response.Body)
		}
	}
	response := post("different bytes")
	var body httpapi.Error
	if err := json.Unmarshal(response.Body.Bytes(), &body); err != nil {
		t.Fatal(err)
	}
	if response.Code != http.StatusBadRequest || body.Code != "bad_request" || !strings.HasPrefix(body.Detail, "file name too long to disambiguate:") {
		t.Fatalf("collision: %d %s", response.Code, response.Body)
	}
	files := filepath.Join(root, id, "files")
	entries, err := os.ReadDir(files)
	if err != nil || len(entries) != 1 || entries[0].Name() != name {
		t.Fatalf("uploaded files after rejection: %v, %v", entries, err)
	}
	if data, err := os.ReadFile(filepath.Join(files, name)); err != nil || string(data) != "original" {
		t.Fatalf("original upload: %q, %v", data, err)
	}
}
