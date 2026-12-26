package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"testing/iotest"
)

func TestCoverageJSONBodyFailuresDoNotReachTransportPorts(t *testing.T) {
	sessions := &admissionWireSessions{wireSessions: wireSessions{posted: make(chan Message, 8)}}
	registrations := make(chan []RemoteToolSpec, 8)
	server := New(Options{Sessions: sessions, RemoteTools: testRemote{registered: registrations}})
	t.Cleanup(server.Close)
	const parsingError = "There was an error parsing the body"
	for _, tc := range []struct {
		name, path, detail string
		body               io.Reader
		status             int
	}{
		{"reader fails", "/api/session/send", parsingError, io.MultiReader(
			strings.NewReader(`{"session_id":"unknown","content":"partial"}`), iotest.ErrReader(errors.New("broken body stream"))), http.StatusBadRequest},
		{"request exceeds hard limit", "/api/session/send", parsingError,
			strings.NewReader(strings.Repeat(" ", HardFrameBytes+1)), http.StatusBadRequest},
		{"raw non UTF-8 on send", "/api/session/send", parsingError,
			strings.NewReader(`{"session_id":"unknown","request_id":"","content":"` + "\xff" + `"}`), http.StatusBadRequest},
		{"raw non UTF-8 before subscribe header check", "/api/session/subscribe", parsingError,
			strings.NewReader(`{"session_id":"` + "\xff" + `"}`), http.StatusBadRequest},
		{"malformed generic DTO before tool host lookup", "/api/tools/register", "JSON decode error",
			strings.NewReader(`{"tools":`), http.StatusUnprocessableEntity},
		{"nonobject generic DTO before tool host lookup", "/api/tools/register", invalidJSONObject,
			strings.NewReader(`[]`), http.StatusUnprocessableEntity},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := httptest.NewRequest(http.MethodPost, tc.path, tc.body)
			request.Header.Set("Content-Type", "application/json")
			response := httptest.NewRecorder()
			server.ServeHTTP(response, request)
			requireJSONTransportError(t, response, tc.status, tc.detail)
			if len(sessions.checked) != 0 || len(sessions.posted) != 0 || len(registrations) != 0 {
				t.Fatalf("rejected body reached a transport port: lookups=%v messages=%d registrations=%d", sessions.checked, len(sessions.posted), len(registrations))
			}
		})
	}
}

type replayTransportSessions struct {
	wireSessions
	subscribed []string
}

func (s *replayTransportSessions) Subscribe(ctx context.Context, client *Client, id string, replay bool, kinds []string) error {
	s.subscribed = append(s.subscribed, id)
	if id == "missing" {
		return &Error{Status: http.StatusNotFound, Detail: "session not found"}
	}
	return s.wireSessions.Subscribe(ctx, client, id, replay, kinds)
}

func TestCoverageJSONReplaySyntaxControlsLiveSubscription(t *testing.T) {
	sessions := &replayTransportSessions{wireSessions: wireSessions{snapshot: "initial history"}}
	server, listener := testServer(t, Options{Sessions: sessions})
	ws := dial(t, listener.URL+"/ws?client_id=replay-coverage", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	if hello.ClientID != "replay-coverage" {
		t.Fatalf("WebSocket client declaration = %q", hello.ClientID)
	}
	post := func(body string) *httptest.ResponseRecorder {
		t.Helper()
		request := httptest.NewRequest(http.MethodPost, "/api/session/subscribe", strings.NewReader(body))
		request.Header.Set("Content-Type", "application/vnd.wing+json; charset=utf-8")
		request.Header.Set("X-Client-Id", hello.ClientID)
		response := httptest.NewRecorder()
		server.ServeHTTP(response, request)
		return response
	}
	for _, tc := range []struct {
		body, detail string
		status       int
	}{
		{`{"session_id":"s","replay":2}`, invalidBoolean, http.StatusUnprocessableEntity},
		{`{"session_id":"s","replay":"flase"}`, invalidBoolean, http.StatusUnprocessableEntity},
		{`{"session_id":"\ud800","replay":false}`, "session_id must be UTF-8 encodable (lone surrogates are not valid UTF-8)", http.StatusBadRequest},
	} {
		requireJSONTransportError(t, post(tc.body), tc.status, tc.detail)
	}
	if len(sessions.subscribed) != 0 {
		t.Fatalf("invalid replay input reached subscription service: %v", sessions.subscribed)
	}
	requireJSONTransportError(t, post(`{"session_id":"missing","replay":true}`), http.StatusNotFound, "session not found")
	if len(sessions.subscribed) != 1 || sessions.subscribed[0] != "missing" {
		t.Fatalf("service lookup boundary = %v", sessions.subscribed)
	}
	for _, tc := range []struct {
		body   string
		replay bool
	}{
		{"\ufeff" + `{"session_id":"s","replay":0}`, false},
		{`{"session_id":"s","replay":1}`, true},
		{`{"session_id":"s","replay":"oFF"}`, false},
		{`{"session_id":"s","replay":"YeS"}`, true},
		{`{"session_id":"s"}`, true},
	} {
		response := post(tc.body)
		if response.Code != http.StatusOK || response.Body.String() != `{"ok":true}` {
			t.Fatalf("subscribe %q: %d %s", tc.body, response.Code, response.Body)
		}
		if tc.replay {
			var frame map[string]string
			readWS(t, ws, &frame)
			if frame["type"] != "sync_session" || frame["session_id"] != "s" || frame["test"] != "initial history" {
				t.Fatalf("replay %q emitted wrong history: %+v", tc.body, frame)
			}
		}
		for _, kind := range []string{"session_init", "context_stats", "delivered"} {
			var frame map[string]string
			readWS(t, ws, &frame)
			if frame["type"] != kind || frame["session_id"] != "s" {
				t.Fatalf("subscribe %q expected %s: %+v", tc.body, kind, frame)
			}
		}
	}
}

func requireJSONTransportError(t *testing.T, response *httptest.ResponseRecorder, status int, detail string) {
	t.Helper()
	var body Error
	if err := json.Unmarshal(response.Body.Bytes(), &body); err != nil || response.Code != status || body.Detail != detail {
		t.Fatalf("status and body = %d %s (%v), want %d %q", response.Code, response.Body, err, status, detail)
	}
}
