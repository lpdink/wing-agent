package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/terminal"
	"github.com/lpdink/wing-agent/gateway/internal/workspace"
	"golang.org/x/sys/unix"
)

func TestWorkspaceHostFiles(t *testing.T) {
	base := t.TempDir()
	if err := os.Mkdir(filepath.Join(base, "z-dir"), 0o700); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"Straße-1.md", "STRASSE-2.md", "hello.html"} {
		if err := os.WriteFile(filepath.Join(base, name), []byte("abcde"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Symlink("hello.html", filepath.Join(base, "linked.html")); err != nil {
		t.Fatal(err)
	}
	if err := unix.Mkfifo(filepath.Join(base, "pipe"), 0o600); err != nil {
		t.Fatal(err)
	}
	_, server := testServer(t, Options{})
	client := &http.Client{Timeout: 5 * time.Second}
	request := func(method, route, path, rangeValue string) (int, http.Header, []byte) {
		t.Helper()
		r, err := http.NewRequest(method, server.URL+"/api/workspace/"+route+"?path="+url.QueryEscape(path), nil)
		if err != nil {
			t.Fatal(err)
		}
		if rangeValue != "" {
			r.Header.Set("Range", rangeValue)
		}
		res, err := client.Do(r)
		if err != nil {
			t.Fatal(err)
		}
		defer res.Body.Close()
		data, err := io.ReadAll(res.Body)
		if err != nil {
			t.Fatal(err)
		}
		return res.StatusCode, res.Header, data
	}
	status, _, data := request("GET", "list", base, "")
	var listing workspace.Listing
	if err := json.Unmarshal(data, &listing); err != nil || status != 200 || listing.Total != 6 || listing.NextOffset != nil ||
		listing.Entries[0].Name != "z-dir" || listing.Entries[4].Name != "Straße-1.md" || listing.Entries[5].Name != "STRASSE-2.md" {
		t.Fatalf("directory list (%d): %s", status, data)
	}
	status, headers, data := request("GET", "read", filepath.Join(base, "linked.html"), "bytes=1-3")
	if status != 206 || string(data) != "bcd" || headers.Get("Content-Range") != "bytes 1-3/5" ||
		headers.Get("Content-Security-Policy") != "sandbox" || headers.Get("X-Content-Type-Options") != "nosniff" ||
		headers.Get("Content-Disposition") != `inline; filename="linked.html"` {
		t.Fatalf("byte range (%d): %s %v", status, data, headers)
	}
	status, headers, data = request("GET", "read", filepath.Join(base, "linked.html"), "bytes=0-99999999999999999999")
	if status != 206 || headers.Get("Content-Range") != "bytes 0-4/5" || string(data) != "abcde" {
		t.Fatalf("oversized range end (%d): %s %v", status, data, headers)
	}
	status, headers, data = request("HEAD", "read", filepath.Join(base, "linked.html"), "")
	if status != 200 || headers.Get("Content-Length") != "5" || headers.Get("Accept-Ranges") != "bytes" || len(data) != 0 {
		t.Fatalf("HEAD (%d): %v length %d", status, headers, len(data))
	}
	status, headers, data = request("GET", "read", filepath.Join(base, "linked.html"), "bytes=7-")
	if status != 416 || headers.Get("Content-Range") != "bytes */5" || len(data) != 0 {
		t.Fatalf("unsatisfied range (%d): %v length %d", status, headers, len(data))
	}
	status, _, data = request("GET", "read", filepath.Join(base, "pipe"), "")
	if status != 400 || !bytes.Contains(data, []byte("not a regular file")) {
		t.Fatalf("FIFO read (%d): %s", status, data)
	}
}

type testListSource struct {
	mu  sync.Mutex
	row *SessionListRow
}

func (s *testListSource) ListRows(context.Context) ([]SessionListRow, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.row == nil {
		return nil, nil
	}
	return []SessionListRow{*s.row}, nil
}

func (s *testListSource) ListChanges(context.Context, []string) ([]*SessionListRow, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return []*SessionListRow{s.row}, nil
}

func TestListWatchGenerationsAndConnectionToken(t *testing.T) {
	source := &testListSource{row: &SessionListRow{ID: "first", SortTime: 123}}
	s, server := testServer(t, Options{SessionList: source})
	one, two := dial(t, server.URL+"/ws", nil), dial(t, server.URL+"/ws", nil)
	var a, b ConnectResponse
	readWS(t, one, &a)
	readWS(t, two, &b)
	if a.SessionListWatch != 1 || !listToken.MatchString(a.SessionListToken) || a.SessionListToken == b.SessionListToken {
		t.Fatalf("list capabilities: %+v %+v", a, b)
	}
	subscribe := server.URL + "/api/session/list/subscribe"
	input := func(generation int, token string) string {
		return fmt.Sprintf(`{"generation":%d,"token":%q}`, generation, token)
	}
	status, data := post(t, subscribe, a.ClientID, input(1, b.SessionListToken))
	if status != 403 {
		t.Fatalf("cross-connection token (%d): %s", status, data)
	}
	status, data = post(t, subscribe, a.ClientID, input(2, a.SessionListToken))
	var snapshot SessionListSnapshot
	if err := json.Unmarshal([]byte(data), &snapshot); err != nil || status != 200 || snapshot.Generation != 2 || snapshot.Seq != 0 ||
		len(snapshot.Sessions) != 1 || snapshot.Sessions[0].ID != "first" || snapshot.Sessions[0].Tags == nil || snapshot.Sessions[0].TagMeta == nil {
		t.Fatalf("snapshot (%d): %s", status, data)
	}
	if status, _ := post(t, subscribe, a.ClientID, input(2, a.SessionListToken)); status != 409 {
		t.Fatalf("generation reuse returned %d", status)
	}
	if status, _ := post(t, server.URL+"/api/session/list/unsubscribe", a.ClientID, input(1, a.SessionListToken)); status != 200 {
		t.Fatalf("stale unsubscribe returned %d", status)
	}
	source.mu.Lock()
	source.row = nil
	source.mu.Unlock()
	s.SessionChanged("first")
	var delta SessionListChanged
	readWS(t, one, &delta)
	if delta.Type != "session_list_changed" || delta.Generation != 2 || delta.Seq != 1 || len(delta.Remove) != 1 || delta.Remove[0] != "first" {
		t.Fatalf("unexpected change: %+v", delta)
	}
	s.ResetSessionList()
	var reset SessionListReset
	readWS(t, one, &reset)
	if reset != (SessionListReset{"session_list_reset", 2, 2}) {
		t.Fatalf("unexpected reset: %+v", reset)
	}
}

type testRemote struct {
	attached, detached chan *Client
	resolved           chan ToolCallResult
	registered         chan []RemoteToolSpec
}

func (p testRemote) Attach(c *Client) { p.attached <- c }
func (p testRemote) Detach(c *Client) { p.detached <- c }
func (p testRemote) Register(_ context.Context, _ *Client, hostID string, specs []RemoteToolSpec) ([]string, error) {
	p.registered <- specs
	return []string{hostID + "." + specs[0].Name}, nil
}
func (p testRemote) Resolve(_ *Client, result ToolCallResult) { p.resolved <- result }

func TestToolRuntimeTransport(t *testing.T) {
	p := testRemote{make(chan *Client, 1), make(chan *Client, 1), make(chan ToolCallResult, 1), make(chan []RemoteToolSpec, 1)}
	s, server := testServer(t, Options{RemoteTools: p, Policy: func() Policy {
		return Policy{AuthEnabled: true, Keys: []APIKey{{"key", RoleToolRuntime}}}
	}})
	ws := dial(t, server.URL+"/ws?client_id=remote&api_key=key", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	c := <-p.attached
	if hello.ClientID != "remote" || hello.SessionListWatch != 0 || s.Client("remote") != c {
		t.Fatalf("unexpected tool handshake: %+v", hello)
	}
	register := func(data string) (int, []byte) {
		t.Helper()
		r, err := http.NewRequest("POST", server.URL+"/api/tools/register", strings.NewReader(data))
		if err != nil {
			t.Fatal(err)
		}
		r.Header.Set("Content-Type", "application/json")
		r.Header.Set("X-API-Key", "key")
		r.Header.Set("X-Client-Id", hello.ClientID)
		res, err := (&http.Client{Timeout: 5 * time.Second}).Do(r)
		if err != nil {
			t.Fatal(err)
		}
		body, err := io.ReadAll(res.Body)
		res.Body.Close()
		if err != nil {
			t.Fatal(err)
		}
		return res.StatusCode, body
	}
	for _, invalid := range []string{
		`{"host_id":null,"tools":[]}`,
		`{"host_id":42,"tools":[]}`,
		`{"host_id":"","tools":[]}`,
		`{"host_id":"default","tools":[]}`,
		`{"host_id":"foo.bar","tools":[]}`,
		`{"host_id":" padded","tools":[]}`,
		`{"host_id":"padded\u3000","tools":[]}`,
		`{"tools":[{"name":"echo","params":[{"type":"string"}]}]}`,
		`{"tools":[{"name":"echo","params":null}]}`,
		`{"tools":[{"name":"echo","description":null}]}`,
		`{"tools":[{"name":"echo","input_schema":{"type":"array"}}]}`,
		`{"tools":[{"name":"echo","input_schema":null}]}`,
		`{"tools":[{"name":"echo","input_schema":{"type":"object"},"params":[{"name":"x","type":"string"}]}]}`,
		`{"tools":[{"name":"echo","input_schema":"object"}]}`,
	} {
		if status, body := register(invalid); status != 422 || len(p.registered) != 0 {
			t.Fatalf("invalid registration reached tool port: %d %s", status, body)
		}
	}
	if status, body := register(`{"tools":[{"name":"echo","params":[{"name":"message","type":"string"}]}]}`); status != 200 || string(body) != `{"ok":true,"registered":["remote.echo"]}` {
		t.Fatalf("register %d: %s", status, body)
	}
	if got := <-p.registered; got[0].Params[0].Name != "message" {
		t.Fatalf("incorrect registration: %+v", got)
	}
	const schema = `{"type":"object","properties":{"limit":{"const":9007199254740993}},"required":["limit"]}`
	if status, body := register(`{"tools":[{"name":"shape","input_schema":` + schema + `}]}`); status != 200 || string(body) != `{"ok":true,"registered":["remote.shape"]}` {
		t.Fatalf("register schema %d: %s", status, body)
	}
	if got := <-p.registered; string(got[0].InputSchema) != schema || len(got[0].Params) != 0 {
		t.Fatalf("changed input_schema: %s %+v", got[0].InputSchema, got[0].Params)
	}
	s.Broadcast(Event{"notice", map[string]string{"type": "notice"}})
	ctx, cancel := context.WithTimeout(t.Context(), time.Second)
	defer cancel()
	if err := c.SendToolCall(ctx, ToolCallRequest{CallID: "call", Name: "echo", Arguments: json.RawMessage(`{"message":"hello"}`)}); err != nil {
		t.Fatal(err)
	}
	var request struct {
		Type string `json:"type"`
		ToolCallRequest
	}
	readWS(t, ws, &request)
	if request.Type != "tool_call_request" || request.CallID != "call" || string(request.Arguments) != `{"message":"hello"}` {
		t.Fatalf("incorrect call frame: %+v", request)
	}
	if err := ws.WriteMessage(websocket.TextMessage, []byte(`{"type":"tool_call_result","result":"ok"}`)); err != nil {
		t.Fatal(err)
	}
	var missingID ErrorFrame
	readWS(t, ws, &missingID)
	if missingID.Type != "error" || !strings.Contains(missingID.Message, "call_id required") || len(p.resolved) != 0 {
		t.Fatalf("missing call_id: %+v, resolved=%d", missingID, len(p.resolved))
	}
	for _, malformed := range []string{
		`{"call_id":null,"result":"ok"}`,
		`{"call_id":"call","result":42}`,
		`{"call_id":"call","content":[]}`,
		`{"call_id":"call","result":"ok","media":null}`,
		`{"call_id":"call","result":"ok","is_error":null}`,
		`{"call_id":"call","result":"ok","session_id":"other"}`,
		`{"call_id":"other","call_id":"call","result":"ok"}`,
		`{"call_id":"call","result":"ok","media":[],"media":[]}`,
	} {
		if err := ws.WriteMessage(websocket.TextMessage, []byte(malformed)); err != nil {
			t.Fatal(err)
		}
		var rejection ErrorFrame
		readWS(t, ws, &rejection)
		if rejection.Type != "error" || len(p.resolved) != 0 {
			t.Fatalf("incorrect malformed result response: %+v", rejection)
		}
	}
	if err := ws.WriteMessage(websocket.TextMessage, []byte(`{"type":"tool_call_result","call_id":"call","result":"hello"}`)); err != nil {
		t.Fatal(err)
	}
	select {
	case got := <-p.resolved:
		if got.CallID != "call" || got.Result != "hello" || got.IsError {
			t.Fatalf("incorrect result: %+v", got)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("no adapter result callback")
	}
	ws.Close()
	select {
	case gone := <-p.detached:
		if gone != c || gone.Context().Err() == nil {
			t.Fatal("detach did not identify the cancelled connection")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("no detach callback")
	}
}

func TestTerminalAttachReplaceAndExit(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("WING_HOME", filepath.Join(home, "wing"))
	terms := terminal.New(nil)
	t.Cleanup(terms.Shutdown)
	_, server := testServer(t, Options{Terminals: terms, SessionWorkspace: func(_ context.Context, id string) (string, error) {
		if id != "example" {
			return "", &Error{Status: 404, Detail: "session not found"}
		}
		return home, nil
	}})
	status, data := post(t, server.URL+"/api/terminal/create", "", `{"cols":80,"rows":24,"shell":"/bin/sh","session_id":"example"}`)
	var created struct {
		Terminal terminal.Info `json:"terminal"`
	}
	if err := json.Unmarshal([]byte(data), &created); err != nil || status != 200 || created.Terminal.ID == "" || !created.Terminal.Alive {
		t.Fatalf("create terminal (%d): %s", status, data)
	}
	path := server.URL + "/ws/term?id=" + created.Terminal.ID
	one := dial(t, path+"&cols=80&rows=24", nil)
	var attached terminal.Attachment
	readWS(t, one, &attached)
	if attached.ID != created.Terminal.ID || attached.Replayed {
		t.Fatalf("first attachment: %+v", attached)
	}
	if kind, replay, err := one.ReadMessage(); err != nil || kind != websocket.BinaryMessage || !bytes.HasPrefix(replay, []byte("\x1b[0m\x1b[2J\x1b[H")) {
		t.Fatalf("first replay: kind=%d data=%q err=%v", kind, replay, err)
	}
	if err := one.WriteMessage(websocket.BinaryMessage, []byte("printf 'ready-%s\\n' \"$WING_SESSION_ID\"\r")); err != nil {
		t.Fatal(err)
	}
	var output []byte
	for !bytes.Contains(output, []byte("ready-example\r\n")) {
		kind, frame, err := one.ReadMessage()
		if err != nil || kind != websocket.BinaryMessage {
			t.Fatalf("PTY output: kind=%d data=%q err=%v", kind, output, err)
		}
		output = append(output, frame...)
	}
	two := dial(t, path+"&cols=101&rows=37", nil)
	readWS(t, two, &attached)
	if attached.Cols != 101 || attached.Rows != 37 {
		t.Fatalf("second attachment: %+v", attached)
	}
	if kind, replay, err := two.ReadMessage(); err != nil || kind != websocket.BinaryMessage || !bytes.Contains(replay, []byte("ready-example\r\n")) {
		t.Fatalf("second replay: kind=%d data=%q err=%v", kind, replay, err)
	}
	for {
		_, _, err := one.ReadMessage()
		if err != nil {
			if !websocket.IsCloseError(err, 4009) || !strings.Contains(err.Error(), "superseded") {
				t.Fatalf("unexpected replacement close: %v", err)
			}
			break
		}
	}
	if err := two.WriteMessage(websocket.BinaryMessage, []byte("exit 7\r")); err != nil {
		t.Fatal(err)
	}
	for {
		kind, data, err := two.ReadMessage()
		if err != nil {
			t.Fatal(err)
		}
		if kind == websocket.TextMessage {
			if string(data) != `{"type":"exit","code":7,"signal":null}` {
				t.Fatalf("unexpected exit: %s", data)
			}
			break
		}
	}
	if status, body := post(t, server.URL+"/api/terminal/close", "", fmt.Sprintf(`{"id":%q}`, created.Terminal.ID)); status != 200 || body != `{"ok":true,"closed":true}` {
		t.Fatalf("close %d: %s", status, body)
	}
}

func TestTerminalExplicitCloseReapsBackgroundGroup(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("WING_HOME", filepath.Join(home, "wing"))
	terms := terminal.New(nil)
	t.Cleanup(terms.Shutdown)
	_, server, gate := gatedServer(t, Options{Terminals: terms})
	status, data := post(t, server.URL+"/api/terminal/create", "", `{"cols":80,"rows":24,"shell":"/bin/sh"}`)
	var created struct {
		Terminal terminal.Info `json:"terminal"`
	}
	if err := json.Unmarshal([]byte(data), &created); err != nil || status != 200 {
		t.Fatalf("create terminal (%d): %s", status, data)
	}
	info := created.Terminal
	ws := dial(t, server.URL+"/ws/term?id="+info.ID+"&cols=80&rows=24", nil)
	var attached terminal.Attachment
	readWS(t, ws, &attached)
	cmd := `nohup sh -c 'trap "" TERM; echo "$$" > child.pid; exec sleep 30' </dev/null >/dev/null 2>&1 &` + "\r"
	if err := ws.WriteMessage(websocket.BinaryMessage, []byte(cmd)); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(5 * time.Second)
	var child int
	for child == 0 && time.Now().Before(deadline) {
		data, _ := os.ReadFile(filepath.Join(home, "child.pid"))
		_, _ = fmt.Sscan(string(data), &child)
		if child == 0 {
			time.Sleep(10 * time.Millisecond)
		}
	}
	if child <= 0 {
		t.Fatal("background process did not start")
	}
	t.Cleanup(func() {
		if sid, _ := unix.Getsid(child); sid == info.PID {
			_ = unix.Kill(child, unix.SIGKILL)
		}
	})
	if pgid, err := unix.Getpgid(child); err != nil || pgid == info.PID {
		t.Fatalf("expected separate job group, got %d (%v)", pgid, err)
	}
	gate.armed.Store(true)
	if err := ws.WriteMessage(websocket.BinaryMessage, []byte("printf 'closing\\n'\r")); err != nil {
		t.Fatal(err)
	}
	gate.waitStart(t)

	closeReq, err := http.NewRequestWithContext(t.Context(), http.MethodPost, server.URL+"/api/terminal/close",
		strings.NewReader(fmt.Sprintf(`{"id":%q}`, info.ID)))
	if err != nil {
		t.Fatal(err)
	}
	closeReq.Header.Set("Content-Type", "application/json")
	type closeResponse struct {
		status int
		body   []byte
		err    error
	}
	closed := make(chan closeResponse, 1)
	go func() {
		res, err := (&http.Client{Timeout: 8 * time.Second}).Do(closeReq)
		if err != nil {
			closed <- closeResponse{err: err}
			return
		}
		defer res.Body.Close()
		body, err := io.ReadAll(res.Body)
		closed <- closeResponse{res.StatusCode, body, err}
	}()
	// The background group keeps HTTP close waiting through its signal grace
	// periods. The viewer can finish its blocked write during that cleanup.
	gate.waitDeadline(t)
	gate.unblock()
	for {
		_, _, err := ws.ReadMessage()
		if err != nil {
			if !websocket.IsCloseError(err, 1000) || !strings.Contains(err.Error(), "terminal closed") {
				t.Fatalf("unexpected explicit close: %v", err)
			}
			break
		}
	}
	res := <-closed
	if res.err != nil || res.status != 200 || string(res.body) != `{"ok":true,"closed":true}` {
		t.Fatalf("close %d: %s (%v)", res.status, res.body, res.err)
	}
	deadline = time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		sid, err := unix.Getsid(child)
		if err != nil || sid != info.PID {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	// Reparented processes may remain zombies under a slow init process.
	out, _ := exec.Command("/bin/ps", "-o", "stat=", "-p", strconv.Itoa(child)).Output()
	if state := strings.TrimSpace(string(out)); state != "" && !strings.HasPrefix(state, "Z") {
		t.Fatalf("background process %d still alive: %s", child, state)
	}
}
