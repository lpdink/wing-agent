package httpapi

import (
	"encoding/json"
	"path/filepath"
	"testing"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/terminal"
)

func TestTerminalClosesBlockedViewerThatExceedsByteBudget(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("WING_HOME", filepath.Join(home, "wing"))
	terms := terminal.New(nil)
	t.Cleanup(terms.Shutdown)
	_, server, gate := gatedServer(t, Options{Terminals: terms})
	status, body := post(t, server.URL+"/api/terminal/create", "", `{"cols":80,"rows":24,"shell":"/bin/sh"}`)
	var result struct{ Terminal terminal.Info }
	if err := json.Unmarshal([]byte(body), &result); err != nil || status != 200 {
		t.Fatalf("create terminal: %d %s (%v)", status, body, err)
	}
	ws := dial(t, server.URL+"/ws/term?cols=80&rows=24&id="+result.Terminal.ID, nil)
	var attached terminal.Attachment
	readWS(t, ws, &attached)
	if kind, _, err := ws.ReadMessage(); err != nil || kind != websocket.BinaryMessage {
		t.Fatalf("read initial replay: kind=%d err=%v", kind, err)
	}

	gate.armed.Store(true)
	if err := ws.WriteMessage(websocket.BinaryMessage, []byte("head -c 9437184 /dev/zero\r")); err != nil {
		t.Fatal(err)
	}
	gate.waitStart(t)
	gate.waitDeadline(t)
	gate.unblock()
	for {
		_, _, err := ws.ReadMessage()
		if err == nil {
			continue
		}
		closeErr, ok := err.(*websocket.CloseError)
		if !ok || closeErr.Code != websocket.CloseTryAgainLater || closeErr.Text != "slow consumer" {
			t.Fatalf("blocked viewer exceeded its budget: %v", err)
		}
		break
	}
}
