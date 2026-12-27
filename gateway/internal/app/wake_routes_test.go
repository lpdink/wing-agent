package app

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/wake"
)

func TestWakeRoutesWithUnavailableDatabase(t *testing.T) {
	_, wakes := newWakeSessionService(t.Context(), Dependencies{}, session.Options{})
	api := httpapi.New(httpapi.Options{Register: wakes.register})
	for _, test := range []struct {
		method, path, body string
		status             int
	}{
		{http.MethodGet, "/api/wake/list?all=bad&all=YES", "", http.StatusOK},
		{http.MethodGet, "/api/wake/list?all=true&all=bad", "", http.StatusUnprocessableEntity},
		{http.MethodGet, "/api/wake/list?all=invalid;other=1", "", http.StatusUnprocessableEntity},
		{http.MethodGet, "/api/wake/list?all=true&all=invalid;other=1", "", http.StatusUnprocessableEntity},
		{http.MethodGet, "/api/wake/list?all=invalid;other=1&%61ll=%59ES", "", http.StatusOK},
		{http.MethodGet, "/api/wake/list?other=1;all=bad", "", http.StatusOK},
		{http.MethodGet, "/api/wake/list?all=%", "", http.StatusUnprocessableEntity},
		{http.MethodGet, "/api/wake/list?all", "", http.StatusUnprocessableEntity},
		{http.MethodPost, "/api/wake/create", `{"Kind":"timer","target_session_id":"s"}`, http.StatusUnprocessableEntity},
		{http.MethodPost, "/api/wake/create", `{"kind":"timer","target_session_id":"s"}`, http.StatusServiceUnavailable},
		{http.MethodPost, "/api/wake/cancel", `{"id":null}`, http.StatusUnprocessableEntity},
		{http.MethodPost, "/api/wake/cancel", `{"id":"1"}`, http.StatusServiceUnavailable},
	} {
		t.Run(test.method+" "+test.path+test.body, func(t *testing.T) {
			request := httptest.NewRequest(test.method, test.path, strings.NewReader(test.body))
			request.Header.Set("Content-Type", "application/json")
			response := httptest.NewRecorder()
			api.ServeHTTP(response, request)
			if response.Code != test.status {
				t.Fatalf("status %d, want %d: %s", response.Code, test.status, response.Body)
			}
			if response.Code == http.StatusOK && response.Body.String() != `{"wakes":[]}` {
				t.Fatalf("unavailable wake list: %s", response.Body)
			}
			if test.method == http.MethodGet && response.Code == http.StatusUnprocessableEntity {
				const expected = `{"error":"validation_error","detail":"Input should be a valid boolean, unable to interpret input"}`
				if response.Body.String() != expected {
					t.Fatalf("query validation response: %s", response.Body)
				}
			}
		})
	}
}

func TestWakeArchiveCancelsPersistedTriggers(t *testing.T) {
	root := t.TempDir()
	files, err := storage.NewFile(filepath.Join(root, "sessions"))
	if err != nil {
		t.Fatal(err)
	}
	db, err := sqlite.Open(t.Context(), filepath.Join(root, "wing.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := db.Close(); err != nil {
			t.Error(err)
		}
	})

	const canonical = "ExistingSession"
	if err := files.SaveMetadata(canonical, storage.Metadata{Tags: []string{"visible"}}); err != nil {
		t.Fatal(err)
	}
	// Old rows can retain the spelling used at registration. Exercise the
	// filesystem's alias behavior where available, with a valid row everywhere.
	stored := strings.ToLower(canonical)
	if name, err := files.ResolveID(stored); err != nil {
		t.Fatal(err)
	} else if name != canonical {
		stored = canonical
	}
	if err := db.WithTx(t.Context(), 0, func(tx *sqlite.Queries) error {
		_, err := tx.ExecContext(t.Context(), `INSERT INTO wake_trigger
			(kind, target_session_id, spec, next_fire_at_ms, remaining_done, prompt, created_at_ms)
			VALUES ('timer', ?, 'in:1h', 3600000, 1, 'old wake', 1000)`, stored)
		return err
	}); err != nil {
		t.Fatal(err)
	}

	notified := make(chan string, 1)
	sessions, wakes := newWakeSessionService(t.Context(), Dependencies{DB: db, Storage: files}, session.Options{
		File: files, OnArchive: func(id string, _ bool) { notified <- id },
	})
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if _, err := wakes.Create(ctx, wake.Registration{
		Kind: wake.Timer, TargetSessionID: stored, Spec: new("in:2h"), Prompt: new("new wake"),
	}, "gateway"); err != nil {
		t.Fatal(err)
	}
	archived := make(chan error, 1)
	go func() {
		_, err := sessions.Archive(ctx, stored, true)
		archived <- err
	}()
	select {
	case err := <-archived:
		if err != nil {
			t.Fatal(err)
		}
	case <-ctx.Done():
		t.Fatal("archive callback blocked resolving a stored trigger")
	}
	select {
	case id := <-notified:
		if id != canonical {
			t.Fatalf("archive callback ID %q, want %q", id, canonical)
		}
	default:
		t.Fatal("original archive callback did not run")
	}

	ports := wakeSessions{service: sessions, files: files}
	if id, err := ports.ResolveSession(ctx, stored); id != canonical || !errors.Is(err, wake.ErrArchived) {
		t.Fatalf("resolve archived wake target: %q %v", id, err)
	}

	api := httpapi.New(httpapi.Options{Register: wakes.register})
	response := httptest.NewRecorder()
	api.ServeHTTP(response, httptest.NewRequest(http.MethodGet, "/api/wake/list?all=1", nil))
	var list wake.ListResponse
	if err := json.Unmarshal(response.Body.Bytes(), &list); err != nil || response.Code != http.StatusOK || len(list.Wakes) != 2 {
		t.Fatalf("list persisted wakes: %d %s (%v)", response.Code, response.Body, err)
	}
	for _, row := range list.Wakes {
		if row.TargetSessionID != canonical || row.State != wake.Canceled || row.NextFireAt != nil || row.FireCount != 0 {
			t.Fatalf("persisted wake after archive: %+v", row)
		}
	}
}
