package httpapi_test

import (
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"image"
	"image/png"
	"io"
	"maps"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/app"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
)

var openAPIOut = flag.String("openapi-out", "", "export the verified gateway document to a new file")

type object = map[string]any

type apiTest struct {
	t        *testing.T
	base     string
	clientID string
	client   *http.Client
	doc      document
	seen     map[string]bool
}

func startAPI(t *testing.T) *apiTest {
	root := t.TempDir()
	t.Setenv("HOME", root)
	wingHome := filepath.Join(root, "wing")
	t.Setenv("WING_HOME", wingHome)
	core := filepath.Join(wingHome, "core")
	if err := os.MkdirAll(core, 0o700); err != nil {
		t.Fatal(err)
	}
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct{ Stream bool }
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			t.Error(err)
			return
		}
		if request.Stream {
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":45,"completion_tokens":7}}`+"\n\ndata: [DONE]\n\n")
		} else {
			w.Header().Set("Content-Type", "application/json")
			fmt.Fprint(w, `{"choices":[{"message":{"role":"assistant","content":"<summary>facts</summary>"},"finish_reason":"stop"}],"usage":{"prompt_tokens":45,"completion_tokens":7}}`)
		}
	}))
	t.Cleanup(upstream.Close)
	config := fmt.Sprintf(`fleet: {enabled: false}
providers:
  - name: probe
    base_url: %q
    api_key: fake
    protocol: openai
    models: [{name: demo, capabilities: {vision: true}}]
agents: [{name: default, model: demo, tools: []}]
`, upstream.URL)
	if err := os.WriteFile(filepath.Join(core, "config.yaml"), []byte(config), 0o600); err != nil {
		t.Fatal(err)
	}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = listener.Close() })
	port := listener.Addr().(*net.TCPAddr).Port
	gateway, err := app.New(t.Context(), app.Options{
		WingHome: wingHome, SessionsPath: filepath.Join(root, "sessions"), LogOutput: io.Discard,
		Port: &port, Shutdown: func() {},
	})
	if err != nil {
		t.Fatal(err)
	}
	served := make(chan error, 1)
	go func() { served <- gateway.Serve(listener) }()
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := gateway.Shutdown(ctx); err != nil {
			t.Error(err)
		}
		if err := <-served; err != nil {
			t.Error(err)
		}
	})

	client := &http.Client{Timeout: 5 * time.Second, Transport: &http.Transport{}}
	t.Cleanup(client.CloseIdleConnections)
	return &apiTest{t: t, base: "http://" + listener.Addr().String(), client: client, clientID: "contract", seen: map[string]bool{}}
}

func (a *apiTest) request(method, path string, body []byte, media string, status int) (http.Header, []byte) {
	t := a.t
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), method, a.base+path, bytes.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if media != "" {
		req.Header.Set("Content-Type", media)
	}
	if needsClient(path) {
		req.Header.Set("X-Client-Id", a.clientID)
	}
	resp, err := a.client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}
	if resp.StatusCode != status {
		t.Fatalf("%s %s: got %d, want %d: %.500s", method, path, resp.StatusCode, status, data)
	}
	return resp.Header, data
}

func needsClient(path string) bool {
	return strings.HasSuffix(path, "/subscribe") || strings.HasSuffix(path, "/unsubscribe") || path == "/api/tools/register"
}

func TestGatewayServesCompleteOpenAPIDocument(t *testing.T) {
	a := startAPI(t)
	var data []byte
	for page, marker := range map[string]string{
		"/docs": "/openapi.json", "/redoc": "/openapi.json",
		"/docs/oauth2-redirect": "oauth2-redirect.js", "/openapi.json": "Wing Gateway API",
	} {
		h, body := a.request("GET", page, nil, "", 200)
		head, empty := a.request("HEAD", page, nil, "", 200)
		media := "text/html"
		if page == "/openapi.json" {
			media = "application/json"
			data = body
		}
		if !strings.HasPrefix(h.Get("Content-Type"), media) || head.Get("Content-Type") != h.Get("Content-Type") ||
			len(empty) != 0 || !bytes.Contains(body, []byte(marker)) || head.Get("Content-Length") != strconv.Itoa(len(body)) {
			t.Fatalf("%s: GET %v (%d bytes), HEAD %v", page, h, len(body), head)
		}
	}
	if err := json.Unmarshal(data, &a.doc); err != nil {
		t.Fatal(err)
	}
	checkDocument(t, a.doc)
	a.exerciseSessions()
	a.exerciseMemory()
	a.exerciseWorkspace()
	a.exerciseSystem()
	a.checkCoverage()
	if *openAPIOut != "" && !t.Failed() {
		var pretty bytes.Buffer
		if err := json.Indent(&pretty, data, "", "  "); err != nil {
			t.Fatal(err)
		}
		file, err := os.OpenFile(*openAPIOut, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := file.Write(append(pretty.Bytes(), '\n')); err != nil {
			t.Error(err)
		}
		if err := file.Close(); err != nil {
			t.Fatal(err)
		}
	}
}

func (a *apiTest) checkCoverage() {
	for path, methods := range a.doc.Paths {
		for method, op := range methods {
			key := strings.ToUpper(method) + " " + path
			if !a.seen[key] {
				a.t.Errorf("no successful HTTP example for %s", key)
			}
			for status := range op.Responses {
				if strings.HasPrefix(status, "2") && !a.seen[key+" -> "+status] {
					a.t.Errorf("no successful HTTP example for %s -> %s", key, status)
				}
			}
			if op.RequestBody == nil {
				continue
			}
			ref := op.RequestBody.Content[jsonMedia].Schema
			if ref == nil {
				continue
			}
			model := a.doc.Components.Schemas[strings.TrimPrefix(ref.Ref, schemaPrefix)]
			if model == nil {
				a.t.Fatalf("%s missing request schema %s", key, ref.Ref)
			}
			for field := range model.Properties {
				if !a.seen[key+"."+field] {
					a.t.Errorf("%s: no successful HTTP example for request field %s", key, field)
				}
			}
		}
	}
}

func TestOpenAPIMissingRouteFailsVisibly(t *testing.T) {
	server := httpapi.New(httpapi.Options{Register: func(router *httpapi.Router) {
		router.HandleFunc("POST", "/api/health", func(http.ResponseWriter, *http.Request) {})
	}})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest("GET", "/openapi.json", nil))
	if recorder.Code != 500 || !strings.Contains(recorder.Body.String(), "Incomplete OpenAPI") {
		t.Fatalf("missing POST contract: %d %.200s", recorder.Code, recorder.Body)
	}
}

const jsonMedia = "application/json"
const rawMedia = "application/octet-stream"

func (a *apiTest) call(method, target, request string, input any, response string) object {
	t := a.t
	t.Helper()
	status := 200
	if target == "/api/memory" {
		status = 201
	}
	if body, ok := input.(object); ok {
		a.checkRequired(method, target, request, body)
	}
	return a.exchange(method, target, request, input, response, status)
}

// Delete each mandatory input from an otherwise valid call. The expected set
// is independent of the document so weakening required also breaks the test.
func (a *apiTest) checkRequired(method, target, request string, body object) {
	t := a.t
	t.Helper()
	var fields []string
	status := 422
	switch request {
	case "CreateSessionRequest", "ResolveAgentRequest", "MemoryListRequest", "MemoryUpdateRequest":
	case "ForkSessionRequest":
		fields = []string{"source_session_id", "target_uuid"}
	case "RewindRequest":
		fields = []string{"session_id", "target_uuid"}
	case "SendMessageRequest", "AsideRequest":
		fields = []string{"session_id", "content"}
	case "SessionListSubscriptionRequest":
		fields = []string{"generation", "token"}
	case "RegisterToolsRequest":
		fields = []string{"tools"}
	case "SettingsSetRequest":
		fields = []string{"document"}
	case "WakeCreateRequest":
		fields = []string{"kind", "target_session_id"}
	case "WakeCancelRequest", "TerminalCloseRequest":
		fields = []string{"id"}
	case "MemoryCreateRequest":
		fields = []string{"summary", "content"}
	case "MemorySearchRequest":
		fields = []string{"text"}
	case "TerminalCreateRequest":
		fields = []string{"cols", "rows"}
		status = 400
	case "ResumeSessionRequest", "SubscribeRequest", "UnsubscribeRequest", "UpdateSessionRequest", "TagSessionRequest",
		"CompactRequest", "InterruptRequest", "ReleaseRequest", "ArchiveRequest":
		fields = []string{"session_id"}
	default:
		t.Fatalf("missing required-field case for %s", request)
	}
	model := a.doc.Components.Schemas[request]
	if model == nil || len(model.Required) != len(fields) {
		t.Fatalf("%s: expected required %v, got %+v", request, fields, model)
	}
	for _, key := range fields {
		if !slices.Contains(model.Required, key) {
			t.Fatalf("%s does not require %s", request, key)
		}
		partial := maps.Clone(body)
		delete(partial, key)
		a.exchange(method, target, request, partial, "ErrorResponse", status)
	}
}

func (a *apiTest) exchange(method, target, request string, input any, response string, status int) object {
	a.t.Helper()
	return a.checkExchange(method, target, request, input, response, status, status < 400)
}

// A schema-valid request can fail when the session window has changed.
func (a *apiTest) checkExchange(method, target, request string, input any, response string, status int, validInput bool) object {
	t := a.t
	t.Helper()
	path, _, _ := strings.Cut(target, "?")
	if strings.HasPrefix(path, "/api/memory/") && method != "POST" {
		path = "/api/memory/{id}"
	}
	key := method + " " + path
	op, ok := a.doc.Paths[path][strings.ToLower(method)]
	if !ok {
		t.Fatalf("missing %s", key)
	}
	var media string
	var payload []byte
	switch {
	case input == nil:
		if op.RequestBody != nil {
			t.Fatalf("%s: unexpected request body", key)
		}
	case op.RequestBody == nil || !op.RequestBody.Required:
		t.Fatalf("%s: missing required request body", key)
	case request == rawMedia:
		media, payload = rawMedia, input.([]byte)
		checkBinary(t, key, *op.RequestBody, media)
	default:
		media = jsonMedia
		var err error
		payload, err = json.Marshal(input)
		if err != nil {
			t.Fatal(err)
		}
		a.checkJSON(key, *op.RequestBody, request, payload, validInput)
	}
	headers, data := a.request(method, target, payload, media, status)
	result, ok := op.Responses[strconv.Itoa(status)]
	if !ok {
		t.Fatalf("%s: undocumented HTTP %d", key, status)
	}
	if status < 400 {
		a.seen[key] = true
		a.seen[key+" -> "+strconv.Itoa(status)] = true
		if obj, ok := input.(object); ok {
			for field := range obj {
				a.seen[key+"."+field] = true
			}
		}
		checkParameters(t, op, method, target)
	}
	t.Logf("%s %s -> %d %s", key, request, status, response)
	if method == "HEAD" {
		length := result.Headers["Content-Length"].Schema
		if len(result.Content) != 0 || length == nil || length.Type != "integer" || len(data) != 0 {
			t.Fatal("HEAD must describe Content-Length and have no body")
		}
		return object{"length": headers.Get("Content-Length")}
	}
	if response == "image/*" || response == "*/*" {
		checkBinary(t, key, result, response)
		return object{"bytes": data, "type": headers.Get("Content-Type")}
	}
	if headers.Get("Content-Type") != jsonMedia {
		t.Fatalf("%s: %v", key, headers)
	}
	value := a.checkJSON(key, result, response, data, true)
	// Memory and error envelopes omit absent values. Other top-level receipts
	// include even defaulted fields, which existing clients consume.
	switch response {
	case "Receipt", "Page", "Detail", "ErrorResponse":
	default:
		for name := range a.doc.Components.Schemas[response].Properties {
			if _, ok := value[name]; !ok {
				t.Errorf("%s: %s did not return %s", key, response, name)
			}
		}
	}
	return value
}

func checkBinary(t *testing.T, key string, body content, media string) {
	t.Helper()
	s := body.Content[media].Schema
	if len(body.Content) != 1 || s == nil || s.Type != "string" || s.Format != "binary" {
		t.Fatalf("%s: missing binary %s schema", key, media)
	}
}

func (a *apiTest) checkJSON(key string, body content, name string, data []byte, valid bool) object {
	t := a.t
	t.Helper()
	s := body.Content[jsonMedia].Schema
	if len(body.Content) != 1 || s == nil || s.Ref != schemaPrefix+name {
		t.Fatalf("%s: expected %s, got %+v", key, name, s)
	}
	var value object
	if err := json.Unmarshal(data, &value); err != nil {
		t.Fatal(err)
	}
	if err := a.doc.Components.Schemas.validate(s, value); (err == nil) != valid {
		t.Fatalf("%s %s: expected valid=%v, got %v (%.320s)", key, name, valid, err, data)
	}
	return value
}

func (a *apiTest) exerciseSessions() {
	t := a.t
	ws, _, err := websocket.DefaultDialer.DialContext(t.Context(), "ws"+strings.TrimPrefix(a.base, "http")+"/ws?client_id=contract", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer ws.Close()
	read := func() object {
		if err := ws.SetReadDeadline(time.Now().Add(5 * time.Second)); err != nil {
			t.Fatal(err)
		}
		var v object
		if err := ws.ReadJSON(&v); err != nil {
			t.Fatal(err)
		}
		return v
	}
	hello := read()
	post := func(path, model string, body object, response string) object {
		t.Helper()
		return a.call("POST", "/api/session/"+path, model, body, response)
	}
	const id = "contract-session"
	target := object{"session_id": id}
	post("create", "CreateSessionRequest", object{"session_id": "parent"}, "CreateSessionResponse")
	create := post("create", "CreateSessionRequest", object{
		"session_id": id, "parent_session_id": "parent", "workspace": t.TempDir(),
		"template_name": "default", "agent": object{"yolo": false}, "tags": []string{"old"},
		"title": "child", "backend": "file", "thinking": false,
	}, "CreateSessionResponse")
	if create["session_id"] != id {
		t.Fatal(create)
	}
	post("update", "UpdateSessionRequest", object{
		"session_id": id, "title": "contract test", "thinking": false, "yolo": false,
		"workspace": t.TempDir(), "agent": "default", "model_id": "demo", "tools": []string{}, "reasoning_effort": "low",
	}, "UpdateSessionResponse")
	post("update", "UpdateSessionRequest", object{
		"session_id": id, "tools_add": []string{"Read"}, "tools_remove": []string{"Bash"},
	}, "UpdateSessionResponse")
	post("tag", "TagSessionRequest", object{"session_id": id, "add": []string{"new"}, "remove": []string{"old"}}, "TagSessionResponse")
	watch := object{"generation": 1, "token": hello["session_list_token"]}
	post("list/subscribe", "SessionListSubscriptionRequest", watch, "SessionListSnapshot")
	post("list/unsubscribe", "SessionListSubscriptionRequest", watch, "OkResponse")
	post("subscribe", "SubscribeRequest", object{"session_id": id, "replay": false, "kinds": []string{"done", "error"}}, "OkResponse")
	nullHost := a.exchange("POST", "/api/tools/register", "RegisterToolsRequest", object{
		"host_id": nil, "tools": []object{},
	}, "ErrorResponse", http.StatusUnprocessableEntity)
	if nullHost["error"] != "validation_error" || nullHost["detail"] != "host_id cannot be null. Omit host_id to use client_id." {
		t.Fatalf("null host_id: %v", nullHost)
	}
	registration := a.call("POST", "/api/tools/register", "RegisterToolsRequest", object{
		"host_id": "desk",
		"tools": []object{
			{"name": "Echo", "params": []object{{"name": "text", "type": "string"}}},
			{"name": "Shape", "input_schema": object{"type": "object", "properties": object{"limit": object{"const": 90.33333333333333}}}},
		},
	}, "RegisterToolsResponse")
	if !slices.Equal(registration["registered"].([]any), []any{"desk.Echo", "desk.Shape"}) {
		t.Fatalf("logical host registration: %v", registration)
	}
	replacement, _, err := websocket.DefaultDialer.DialContext(t.Context(), "ws"+strings.TrimPrefix(a.base, "http")+"/ws?client_id=next", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer replacement.Close()
	if err := replacement.SetReadDeadline(time.Now().Add(5 * time.Second)); err != nil {
		t.Fatal(err)
	}
	var connected httpapi.ConnectResponse
	if err := replacement.ReadJSON(&connected); err != nil || connected.ClientID != "next" {
		t.Fatalf("replacement connection: %+v, %v", connected, err)
	}
	next := *a
	next.clientID = connected.ClientID
	empty := object{"host_id": "desk", "tools": []object{}}
	next.call("POST", "/api/tools/register", "RegisterToolsRequest", empty, "RegisterToolsResponse")
	conflict := a.checkExchange("POST", "/api/tools/register", "RegisterToolsRequest", empty, "ErrorResponse", 409, true)
	if conflict["error"] != "tool_host_superseded" {
		t.Fatalf("stale registration: %v", conflict)
	}
	var imageData bytes.Buffer
	if err := png.Encode(&imageData, image.NewRGBA(image.Rect(0, 0, 2, 2))); err != nil {
		t.Fatal(err)
	}
	media := a.call("POST", "/api/session/media?session_id="+id+"&name=test.png", rawMedia, imageData.Bytes(), "MediaUploadResponse")["media"].(object)
	got := a.call("GET", "/api/session/media?session_id="+id+"&media_id="+media["id"].(string), "", nil, "image/*")
	if got["type"] != "image/png" || !bytes.Equal(got["bytes"].([]byte), imageData.Bytes()) {
		t.Fatal("media did not round trip")
	}
	a.call("POST", "/api/session/files?session_id="+id+"&name=hello.txt", rawMedia, []byte("hello"), "FileUploadResponse")
	post("send", "SendMessageRequest", object{
		"session_id": id, "request_id": "seed", "content": "remember", "media": []object{media},
		"origin_session_id": "parent", "tool_call_id": nil,
	}, "SendMessageResponse")
	var eventID string
	for {
		frame := read()
		if frame["type"] == "error" {
			t.Fatal(frame)
		}
		if frame["type"] == "done" {
			eventID = frame["uuid"].(string)
			break
		}
	}
	post("unsubscribe", "UnsubscribeRequest", target, "OkResponse")
	for path, name := range map[string]string{
		"get": "SessionGetResponse", "info": "SessionInfoResponse", "status": "SessionStatusResponse",
		"cache": "SessionCacheResponse",
	} {
		suffix := "?session_id=" + id
		if path == "cache" {
			suffix += "&limit=5"
		}
		a.call("GET", "/api/session/"+path+suffix, "", nil, name)
	}
	listing := a.call("GET", "/api/session/list?status=idle&tag=new&parent=parent", "", nil, "SessionListResponse")
	if rows := listing["sessions"].([]any); len(rows) != 1 || rows[0].(object)["id"] != id {
		t.Fatalf("unexpected filtered rows %v", rows)
	}
	usage := "/api/usage?group_by=day&limit=2&tree=false&session_id=" + id + "&since=all&until=" + time.Now().Format(time.DateOnly)
	a.call("GET", usage, "", nil, "UsageResponse")
	wake := a.call("POST", "/api/wake/create", "WakeCreateRequest", object{
		"kind": "timer", "target_session_id": id, "prompt": "later", "spec": "at:2099-01-01T00:00:00",
	}, "WakeCreateResponse")
	sub := a.call("POST", "/api/wake/create", "WakeCreateRequest", object{
		"kind": "session", "source_session_id": id, "target_session_id": "parent", "on_events": "done", "times": 2, "cycle_guard": true,
	}, "WakeCreateResponse")
	a.call("GET", "/api/wake/list?all=true", "", nil, "WakeListResponse")
	a.call("POST", "/api/wake/cancel", "WakeCancelRequest", object{"id": sub["wake"].(object)["id"]}, "WakeCancelResponse")
	a.call("POST", "/api/wake/cancel", "WakeCancelRequest", object{"id": wake["wake"].(object)["id"]}, "WakeCancelResponse")
	post("aside", "AsideRequest", object{"session_id": id, "content": "details?", "request_id": "side"}, "AsideResponse")
	post("interrupt", "InterruptRequest", target, "OkResponse")
	const branches = "/api/session/branches?session_id=" + id
	choices := a.call("GET", branches, "", nil, "BranchesResponse")["targets"].([]any)
	if len(choices) != 2 || choices[0].(object)["content"] != "remember" || choices[1].(object)["uuid"] != "current" {
		t.Fatalf("unexpected branch targets: %v", choices)
	}
	expired := choices[0].(object)["uuid"].(string)
	fork := post("fork", "ForkSessionRequest", object{"source_session_id": id, "target_uuid": "current"}, "ForkSessionResponse")
	rewind := post("rewind", "RewindRequest", object{"session_id": id, "target_uuid": "current"}, "RewindResponse")
	if fork["draft"] != "" || rewind["draft"] != nil {
		t.Fatalf("unexpected current drafts: fork=%v rewind=%v", fork, rewind)
	}
	post("compact", "CompactRequest", object{"session_id": id, "instruction": "preserve"}, "CompactResponse")
	for _, tc := range []struct {
		uuid       string
		forkStatus int
		detail     string
	}{
		{expired, 400, "active window"},
		{"  ", 400, "blank UUID"},
		{eventID, 404, "is not a message node"},
		{"unknown", 404, "not found in history"},
	} {
		forkError := a.checkExchange("POST", "/api/session/fork", "ForkSessionRequest",
			object{"source_session_id": id, "target_uuid": tc.uuid}, "ErrorResponse", tc.forkStatus, true)
		refused := a.checkExchange("POST", "/api/session/rewind", "RewindRequest",
			object{"session_id": id, "target_uuid": tc.uuid}, "ErrorResponse", 400, true)
		code := "bad_request"
		if tc.forkStatus == 404 {
			code = "branch_target_not_found"
		}
		if forkError["error"] != code || refused["error"] != "bad_request" || forkError["detail"] != refused["detail"] ||
			!strings.Contains(refused["detail"].(string), tc.detail) {
			t.Errorf("wrong rejection for %q: fork=%v rewind=%v", tc.uuid, forkError, refused)
		}
	}
	checkUnavailable := func(code string) {
		t.Helper()
		for _, body := range []object{
			a.exchange("GET", branches, "", nil, "ErrorResponse", 404),
			a.checkExchange("POST", "/api/session/fork", "ForkSessionRequest",
				object{"source_session_id": id, "target_uuid": "current"}, "ErrorResponse", 404, true),
			a.checkExchange("POST", "/api/session/rewind", "RewindRequest",
				object{"session_id": id, "target_uuid": "current"}, "ErrorResponse", 404, true),
		} {
			if body["error"] != code || (code == "not_found" && body["detail"] != "session not found") {
				t.Errorf("expected %s, got %v", code, body)
			}
		}
	}
	post("release", "ReleaseRequest", target, "ReleaseResponse")
	checkUnavailable("not_found")
	post("resume", "ResumeSessionRequest", object{"session_id": id, "agent": object{"model_id": "demo"}}, "ResumeSessionResponse")
	if result := post("archive", "ArchiveRequest", target, "ArchiveResponse"); result["archived"] != true {
		t.Fatal(result)
	}
	checkUnavailable("session_archived")
	a.call("GET", "/api/session/archive", "", nil, "ArchivedSessionsResponse")
	post("archive", "ArchiveRequest", object{"session_id": id, "archived": false}, "ArchiveResponse")
}

func (a *apiTest) exerciseMemory() {
	const root = "/api/memory"
	note := object{"summary": "contract", "content": "saved"}
	receipt := a.call("POST", root, "MemoryCreateRequest", note, "Receipt")
	if _, ok := receipt["session_id"]; ok {
		a.t.Fatal(receipt)
	}
	path := fmt.Sprintf("%s/%.0f", root, receipt["id"])
	origin := object{"session_id": "contract", "model_name": "demo"}
	a.call("POST", root, "MemoryCreateRequest", object{"summary": "origin", "content": "known", "origin": origin}, "Receipt")
	a.call("POST", root+"/list", "MemoryListRequest", object{}, "Page")
	a.call("POST", root+"/search", "MemorySearchRequest", object{"text": "contract"}, "Page")
	filters := object{
		"sources": []string{"explicit"}, "session_id": "contract", "workspace": "/example", "model_name": "demo",
		"message_uuid": "example", "since": "2020-01-01T00:00:00Z", "until": "2099-01-01T00:00:00Z", "limit": 1, "offset": 0,
	}
	a.call("POST", root+"/list", "MemoryListRequest", filters, "Page")
	search := maps.Clone(filters)
	search["text"] = "example"
	a.call("POST", root+"/search", "MemorySearchRequest", search, "Page")
	for field := range filters {
		a.exchange("POST", root+"/list", "MemoryListRequest", object{field: nil}, "ErrorResponse", 422)
		a.exchange("POST", root+"/search", "MemorySearchRequest", object{"text": "contract", field: nil}, "ErrorResponse", 422)
	}
	for _, invalid := range []any{nil, object{"session_id": "contract", "model_name": "demo", "workspace": nil}, object{"session_id": "contract"}} {
		a.exchange("POST", root, "MemoryCreateRequest", object{"summary": "invalid", "content": "bad", "origin": invalid}, "ErrorResponse", 422)
	}
	a.exchange("POST", root+"/list", "MemoryListRequest", object{"sources": []any{nil}}, "ErrorResponse", 422)
	a.exchange("POST", root+"/list", "MemoryListRequest", object{"text": "bad"}, "ErrorResponse", 422)
	a.exchange("POST", root+"/search", "MemorySearchRequest", object{"text": nil}, "ErrorResponse", 422)
	a.exchange("PATCH", path, "MemoryUpdateRequest", object{}, "ErrorResponse", 400)
	for _, body := range []object{{"summary": nil, "content": "bad"}, {"summary": "bad", "content": nil}, {"content": "bad", "origin": origin}} {
		a.exchange("PATCH", path, "MemoryUpdateRequest", body, "ErrorResponse", 422)
	}
	a.call("PATCH", path, "MemoryUpdateRequest", object{"summary": "edited"}, "Receipt")
	if detail := a.call("GET", path, "", nil, "Detail"); detail["content"] != "saved" || detail["summary"] != "edited" {
		a.t.Fatal(detail)
	}
	a.call("PATCH", path, "MemoryUpdateRequest", object{"content": "new"}, "Receipt")
	a.call("DELETE", path, "", nil, "MemoryDeleteResponse")
}

func (a *apiTest) exerciseWorkspace() {
	dir := a.t.TempDir()
	file := filepath.Join(dir, "example.txt")
	if err := os.WriteFile(file, []byte("example"), 0o600); err != nil {
		a.t.Fatal(err)
	}
	a.call("GET", "/api/workspace/roots", "", nil, "WorkspaceRootsResponse")
	a.call("GET", "/api/workspace/list?path="+url.QueryEscape(dir)+"&limit=1&offset=0", "", nil, "WorkspaceListResponse")
	a.call("GET", "/api/workspace/stat?path="+url.QueryEscape(file), "", nil, "WorkspaceEntry")
	path := "/api/workspace/read?path=" + url.QueryEscape(file)
	got := a.call("GET", path, "", nil, "*/*")
	head := a.call("HEAD", path, "", nil, "")
	if string(got["bytes"].([]byte)) != "example" || !strings.HasPrefix(got["type"].(string), "text/plain") || head["length"] != "7" {
		a.t.Fatalf("read: %v, HEAD: %v", got, head)
	}
	term := a.call("POST", "/api/terminal/create", "TerminalCreateRequest", object{
		"cols": 80, "rows": 24, "cwd": dir, "shell": "/bin/sh", "session_id": "parent",
	}, "TerminalCreateResponse")
	a.call("GET", "/api/terminal/list", "", nil, "TerminalListResponse")
	a.call("POST", "/api/terminal/close", "TerminalCloseRequest", object{"id": term["terminal"].(object)["id"]}, "TerminalCloseResponse")
}

func (a *apiTest) exerciseSystem() {
	for path, name := range map[string]string{
		"health": "HealthResponse", "commands": "CommandsResponse", "models": "ModelsResponse",
		"agents": "AgentsResponse", "tools": "ToolsListResponse", "settings/schema": "SettingsSchemaResponse",
		"settings/status": "SettingsStatusResponse", "fleet/hosts": "FleetHostsResponse",
	} {
		a.call("GET", "/api/"+path, "", nil, name)
	}
	a.call("POST", "/api/agent/resolve", "ResolveAgentRequest", object{
		"template": "default", "agent": object{"yolo": false}, "thinking": false, "workspace": a.t.TempDir(),
	}, "ResolvedAgent")
	a.call("POST", "/api/fleet/refresh", "", nil, "FleetHostsResponse")
	cfg := a.call("GET", "/api/settings/get", "", nil, "SettingsGetResponse")
	if cfg["initial_template"] != false {
		a.t.Fatal("configured gateway must report initial_template=false")
	}
	delete(cfg, "initial_template")
	models := a.doc.Components.Schemas
	if models.validate(models["SettingsGetResponse"], cfg) == nil {
		a.t.Fatal("settings/get must require initial_template")
	}
	saved := a.call("POST", "/api/settings/set", "SettingsSetRequest", object{
		"base": cfg["fingerprint"], "document": cfg["values"],
	}, "SettingsSetResponse")
	if saved["ok"] != true {
		a.t.Fatal(saved)
	}
	a.call("POST", "/api/system/reload", "", nil, "ReloadResponse")
	a.call("POST", "/api/shutdown", "", nil, "ShutdownResponse")
}
