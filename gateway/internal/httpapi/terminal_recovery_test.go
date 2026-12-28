package httpapi

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/terminal"
)

func TestTerminalBadResizeReleasesViewerButKeepsSessionPTY(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	var reapedID, reason string
	terms := terminal.New(func(id, why string) { reapedID, reason = id, why })
	t.Cleanup(terms.Shutdown)
	s, server := testServer(t, Options{Terminals: terms, SessionWorkspace: func(_ context.Context, id string) (string, error) {
		if id != "session" {
			return "", &Error{Status: 404, Detail: "session not found"}
		}
		return home, nil
	}})
	create := server.URL + "/api/terminal/create"
	cwd := t.TempDir()
	options := func(session, shell string) string {
		return fmt.Sprintf(`{"session_id":%q,"cwd":%q,"shell":%q,"cols":80,"rows":24}`, session, cwd, shell)
	}
	if code, body := post(t, create, "", options("missing", "/bin/sh")); code != 404 ||
		!strings.Contains(body, "session not found") {
		t.Fatalf("explicit cwd skipped session lookup: %d %s", code, body)
	}
	if code, body := post(t, create, "", options("session", filepath.Join(home, "absent"))); code != 400 ||
		!strings.Contains(body, "[Errno 2]") {
		t.Fatalf("spawn: %d %s", code, body)
	}
	code, body := post(t, create, "", options("session", "/bin/sh"))
	var created struct{ Terminal terminal.Info }
	if code != 200 || json.Unmarshal([]byte(body), &created) != nil || created.Terminal.CWD != cwd {
		t.Fatalf("create: %d %s", code, body)
	}
	id := created.Terminal.ID
	endpoint := server.URL + "/ws/term?id=" + id
	url := endpoint + "&cols=80&rows=24"
	ws := dial(t, url, nil)
	var attached terminal.Attachment
	readWS(t, ws, &attached)
	if attached.PID != created.Terminal.PID {
		t.Fatalf("attached: %+v", attached)
	}
	// A failed replacement must leave the existing viewer in control.
	invalid := dial(t, endpoint+"&cols=0&rows=24", nil)
	if _, _, err := invalid.ReadMessage(); !websocket.IsCloseError(err, 4008) {
		t.Fatalf("invalid replacement: %v", err)
	}
	for _, input := range []string{`{"type":"resize","cols":96,"rows":32}`, `{"type":"resize","cols":0,"rows":32}`} {
		if err := ws.WriteMessage(websocket.TextMessage, []byte(input)); err != nil {
			t.Fatal(err)
		}
	}
	for {
		if _, _, err := ws.ReadMessage(); err != nil {
			if !websocket.IsCloseError(err, 4008) {
				t.Fatalf("invalid resize: %v", err)
			}
			break
		}
	}
	list := httptest.NewRecorder()
	s.ServeHTTP(list, httptest.NewRequest("GET", "/api/terminal/list", nil))
	var state struct{ Terminals []terminal.Info }
	if list.Code != 200 || json.Unmarshal(list.Body.Bytes(), &state) != nil || len(state.Terminals) != 1 {
		t.Fatalf("list: %d %s", list.Code, list.Body)
	}
	// Check the list snapshot after consecutive resize frames. The reattach probe verifies the PTY with stty.
	if got := state.Terminals[0]; got.ID != id || !got.Alive || got.Cols != 96 || got.Rows != 32 {
		t.Fatalf("last good resize lost: %+v", got)
	}
	closeURL := server.URL + "/api/terminal/close"
	if code, body := post(t, closeURL, "", `{}`); code != 422 || !strings.Contains(body, "id") {
		t.Fatalf("missing id: %d %s", code, body)
	}
	// The close frame can arrive before the handler defers run.
	timeout := time.After(5 * time.Second)
	retry := time.NewTicker(time.Millisecond)
	defer retry.Stop()
	for terms.Get(id) != nil {
		select {
		case now := <-retry.C:
			terms.Reap(now.Add(terminal.IdleTTL))
		case <-timeout:
			t.Fatal("invalid resize left the viewer attached past the idle deadline")
		}
	}
	if reapedID != id || reason != "idle" {
		t.Fatalf("reaped %q for %q, want %q for idle", reapedID, reason, id)
	}
	if _, _, err := dial(t, url, nil).ReadMessage(); !websocket.IsCloseError(err, 4004) {
		t.Fatalf("attach after idle reap: %v", err)
	}
}
