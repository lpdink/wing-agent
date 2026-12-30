package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http/httptest"
	"strings"
	"testing"
	"testing/iotest"
	"time"
)

func TestInterruptedUploadOnlyCommitsCompleteRetry(t *testing.T) {
	files := &uploadProbe{}
	s := New(Options{SessionFiles: files})
	t.Cleanup(s.Close)
	const url = "/api/session/files?session_id=here&name=progress+75%25.txt"
	partial := io.MultiReader(strings.NewReader("ab"), iotest.ErrReader(io.ErrUnexpectedEOF))
	failed := httptest.NewRecorder()
	s.ServeHTTP(failed, httptest.NewRequest("POST", url, partial))
	requireJSONTransportError(t, failed, 400, "There was an error parsing the body")
	if files.commits != 0 {
		t.Fatal("partial body committed")
	}
	retry := httptest.NewRecorder()
	s.ServeHTTP(retry, httptest.NewRequest("POST", url, strings.NewReader("abcd")))
	var receipt struct {
		OK   bool
		File FileRef
	}
	if retry.Code != 200 || json.Unmarshal(retry.Body.Bytes(), &receipt) != nil || !receipt.OK ||
		receipt.File.Name != "progress 75%.txt" || receipt.File.Bytes != 4 || files.commits != 1 || files.preflight != 2 {
		t.Fatalf("retry: %d %s, storage: %+v", retry.Code, retry.Body, files)
	}
}

func TestShutdownReleasesBlockedToolDispatchAndRejectsStaleHandle(t *testing.T) {
	remote := testRemote{attached: make(chan *Client, 1), detached: make(chan *Client, 1)}
	s, server, gate := gatedServer(t, Options{RemoteTools: remote})
	socket := dial(t, server.URL+"/ws?client_id=reader", nil)
	var hello ConnectResponse
	readWS(t, socket, &hello)
	host := s.Client(hello.ClientID)
	if host == nil {
		t.Fatal("missing connected tool host")
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	call := ToolCallRequest{Name: "read", CallID: "cancelled"}
	canceled, stop := context.WithCancel(ctx)
	stop()
	if err := host.SendToolCall(canceled, call); !errors.Is(err, context.Canceled) {
		t.Fatalf("dispatch after cancellation: %v", err)
	}
	call.CallID = "first"
	if err := host.SendToolCall(ctx, call); err != nil {
		t.Fatal(err)
	}
	var request ToolCallRequest
	readWS(t, socket, &request)
	if request.CallID != "first" || string(request.Arguments) != "{}" {
		t.Fatalf("unexpected dispatch: %+v", request)
	}
	gate.armed.Store(true)
	call.CallID = "blocked"
	result := make(chan error, 1)
	go func() { result <- host.SendToolCall(ctx, call) }()
	gate.waitStart(t)
	s.Close()
	select {
	case err := <-result:
		if !errors.Is(err, errDisconnected) {
			t.Fatalf("blocked dispatch: %v", err)
		}
	case <-ctx.Done():
		t.Fatal("dispatch waited on the socket during shutdown")
	}
	select {
	case <-host.Detached():
	case <-ctx.Done():
		t.Fatal("host did not detach")
	}
	if err := host.SendToolCall(ctx, call); !errors.Is(err, errDisconnected) {
		t.Fatalf("stale dispatch: %v", err)
	}
	gate.unblock()
}

type retryMediaFiles struct {
	uploadProbe
	id   string
	data []byte
}

func (f *retryMediaFiles) UploadMedia(_ context.Context, upload Upload, data []byte) (MediaRef, error) {
	f.commits++
	if f.commits == 1 {
		return MediaRef{}, &Error{Status: 503, Detail: "write unavailable"}
	}
	f.data = data
	return MediaRef{ID: f.id, Bytes: int64(len(data)), Name: upload.Name}, nil
}

func (f *retryMediaFiles) ResolveMediaSession(context.Context, string) (MediaReader, error) {
	return func(_ context.Context, id MediaID) ([]byte, error) {
		if id.String() != f.id {
			return nil, nil
		}
		f.reads++
		if f.reads == 1 {
			return nil, &Error{Status: 503, Detail: "read unavailable"}
		}
		return f.data, nil
	}, nil
}

func TestMediaRetryOnlyCachesSuccessfulRead(t *testing.T) {
	files := &retryMediaFiles{id: strings.Repeat("a", 64)}
	s := New(Options{SessionFiles: files})
	t.Cleanup(s.Close)
	const path = "/api/session/media?session_id=here"
	upload := func() *httptest.ResponseRecorder {
		response := httptest.NewRecorder()
		s.ServeHTTP(response, httptest.NewRequest("POST", path+"&name=scan", strings.NewReader("data")))
		return response
	}
	requireJSONTransportError(t, upload(), 503, "write unavailable")
	saved := upload()
	var receipt struct{ Media MediaRef }
	if saved.Code != 200 || json.Unmarshal(saved.Body.Bytes(), &receipt) != nil || receipt.Media.ID != files.id ||
		receipt.Media.Bytes != 4 {
		t.Fatalf("media upload: %d %s", saved.Code, saved.Body)
	}
	read := func() *httptest.ResponseRecorder {
		response := httptest.NewRecorder()
		s.ServeHTTP(response, httptest.NewRequest("GET", path+"&media_id="+receipt.Media.ID, nil))
		return response
	}
	failure := read()
	requireJSONTransportError(t, failure, 503, "read unavailable")
	failedHeaders := failure.Result().Header
	if failedHeaders.Get("ETag") != "" || failedHeaders.Get("Cache-Control") != "" {
		t.Fatalf("cacheable failure: %v", failedHeaders)
	}
	result := read()
	headers := result.Result().Header
	if result.Code != 200 || result.Body.String() != "data" || headers.Get("ETag") != `"`+files.id+`"` ||
		!strings.Contains(headers.Get("Cache-Control"), "immutable") {
		t.Fatalf("retry: %d %v %s", result.Code, headers, result.Body)
	}
}

type retryToolHost struct{ testRemote }

func (h retryToolHost) Register(ctx context.Context, c *Client, hostID string, specs []RemoteToolSpec) ([]string, error) {
	if len(specs) == 0 {
		return nil, nil
	}
	if specs[0].Name == "busy" {
		return nil, errors.New("tool already registered")
	}
	return h.testRemote.Register(ctx, c, hostID, specs)
}

func TestToolRegistrationRequiresLiveDeclaredConnectionAndAllowsRetry(t *testing.T) {
	host := retryToolHost{testRemote{
		attached: make(chan *Client, 1), detached: make(chan *Client, 1),
		registered: make(chan []RemoteToolSpec, 1),
	}}
	s, server := testServer(t, Options{RemoteTools: host})
	url := server.URL + "/api/tools/register"
	const body = `{"tools":[{"name":"join","params":[{"name":"lines","type":"array","items":"string","required":true}]}]}`
	anonymous := dial(t, server.URL+"/ws", nil)
	var hello ConnectResponse
	readWS(t, anonymous, &hello)
	if code, data := post(t, url, hello.ClientID, body); code != 400 || !strings.Contains(data, "no active WebSocket") {
		t.Fatalf("anonymous registration: %d %s", code, data)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if err := s.Client(hello.ClientID).SendToolCall(ctx, ToolCallRequest{}); !errors.Is(err, errDisconnected) {
		t.Fatalf("dispatch to anonymous socket: %v", err)
	}
	socket := dial(t, server.URL+"/ws?client_id=notes", nil)
	readWS(t, socket, &hello)
	if code, data := post(t, url, hello.ClientID, `{"tools":[{"name":"busy"}]}`); code != 400 ||
		!strings.Contains(data, "tool already registered") {
		t.Fatalf("registration conflict: %d %s", code, data)
	}
	if code, data := post(t, url, hello.ClientID, body); code != 200 || data != `{"ok":true,"registered":["notes.join"]}` {
		t.Fatalf("registration retry: %d %s", code, data)
	}
	select {
	case specs := <-host.registered:
		if len(specs) != 1 || len(specs[0].Params) != 1 {
			t.Fatalf("retry specs: %+v", specs)
		}
		param := specs[0].Params[0]
		if param.Required == nil || !*param.Required || string(param.Items) != `"string"` {
			t.Fatalf("lost array parameter: %+v", param)
		}
	default:
		t.Fatal("missing registration")
	}
	if code, data := post(t, url, hello.ClientID, `{"tools":[]}`); code != 200 || data != `{"ok":true,"registered":[]}` {
		t.Fatalf("empty registration: %d %s", code, data)
	}
	client := s.Client(hello.ClientID)
	socket.Close()
	select {
	case <-client.Detached():
	case <-time.After(5 * time.Second):
		t.Fatal("tool host not detached")
	}
	if code, data := post(t, url, hello.ClientID, body); code != 400 || !strings.Contains(data, "no active WebSocket") {
		t.Fatalf("stale registration: %d %s", code, data)
	}
}

func TestEventEncodingFailureDoesNotDeliverPartialBatch(t *testing.T) {
	s, server := testServer(t, Options{})
	socket := dial(t, server.URL+"/ws", nil)
	var hello ConnectResponse
	readWS(t, socket, &hello)
	c := s.Client(hello.ClientID)
	first := Event{"session_init", map[string]string{"type": "session_init", "session_id": "s"}}
	if c.Enqueue(first, Event{"context_stats", json.RawMessage(`{"type":`)}) {
		t.Fatal("incomplete batch accepted")
	}
	stats := Event{"context_stats", map[string]string{"type": "context_stats", "session_id": "s"}}
	if !c.Enqueue(first, stats) {
		t.Fatal("corrected batch not accepted")
	}
	s.Broadcast(Event{"llm_call_finished", map[string]string{"type": "llm_call_finished"}})
	s.Broadcast(Event{"done", map[string]string{"type": "done", "session_id": "s"}})
	for _, kind := range []string{"session_init", "context_stats", "done"} {
		var frame EventHeader
		readWS(t, socket, &frame)
		if frame.Type != kind || frame.SessionID != "s" {
			t.Fatalf("want %s after retry, got %+v", kind, frame)
		}
	}
}

type acceptedMessages struct{ wireSessions }

func (s acceptedMessages) Post(_ context.Context, m Message) error {
	s.posted <- m
	return nil
}

func TestHTTPSendReceiptMatchesOnlyAdmittedMessage(t *testing.T) {
	messages := make(chan Message, 2)
	_, server := testServer(t, Options{Sessions: acceptedMessages{wireSessions{posted: messages}}})
	url := server.URL + "/api/session/send"
	const body = `{"session_id":"here","content":"look","media":[{"id":"scan","mime":"image/png","bytes":32,"width":1`
	if code, data := post(t, url, "", body+`}]}`); code != 422 || !strings.Contains(data, "Field required") {
		t.Fatalf("incomplete media reference: %d %s", code, data)
	}
	code, data := post(t, url, "", body+`,"height":1}]}`)
	var receipt struct {
		OK        bool
		RequestID string `json:"request_id"`
	}
	if code != 200 || json.Unmarshal([]byte(data), &receipt) != nil || !receipt.OK || receipt.RequestID == "" {
		t.Fatalf("send: %d %s", code, data)
	}
	if len(messages) != 1 {
		t.Fatalf("admitted %d messages, want one", len(messages))
	}
	got := <-messages
	if got.RequestID != receipt.RequestID || got.Client != nil || got.SessionID != "here" || got.Content != "look" ||
		len(got.Media) != 1 || got.Media[0].Height != 1 {
		t.Fatalf("admitted %+v, receipt %s", got, data)
	}
}

func TestToolRegistrationUploadCannotFollowReusedClientID(t *testing.T) {
	remote := testRemote{
		attached: make(chan *Client, 2), detached: make(chan *Client, 2),
		registered: make(chan []RemoteToolSpec, 1),
	}
	s, server := testServer(t, Options{RemoteTools: remote})
	url := server.URL + "/ws?client_id=desk"
	old := dial(t, url, nil)
	var hello ConnectResponse
	readWS(t, old, &hello)
	client := s.Client(hello.ClientID)
	body, upload := io.Pipe()
	defer upload.Close()
	r := httptest.NewRequest("POST", "/api/tools/register", body)
	r.Header.Set("Content-Type", "application/json")
	r.Header.Set("X-Client-Id", hello.ClientID)
	response := httptest.NewRecorder()
	done := make(chan struct{})
	go func() {
		defer close(done)
		defer body.Close()
		s.ServeHTTP(response, r)
	}()
	if _, err := io.WriteString(upload, `{"tools":[{"name":"stale"}]}`); err != nil {
		t.Fatal(err)
	}
	old.Close()
	select {
	case <-client.Detached():
	case <-time.After(5 * time.Second):
		t.Fatal("old socket still attached")
	}
	fresh := dial(t, url, nil)
	readWS(t, fresh, &hello)
	upload.Close()
	<-done
	if response.Code != 400 || len(remote.registered) != 0 {
		t.Fatalf("registration inherited by new socket: %d %s", response.Code, response.Body)
	}
}
