package httpapi

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/terminal"
)

func TestDecodedSegmentsSelectRouteAndReportTemplate(t *testing.T) {
	const pattern = "/api/memory/{id}"
	var observed string
	s := New(Options{
		Register: func(r *Router) {
			r.HandleFunc("GET", pattern, func(w http.ResponseWriter, r *http.Request) {
				_, _ = io.WriteString(w, r.PathValue("id"))
			})
			r.HandleFunc("POST", "/api/memory/list", func(w http.ResponseWriter, _ *http.Request) {
				_, _ = io.WriteString(w, "listing")
			})
		},
		OnHTTPRequest: func(_, _, route string, _ int, _ time.Duration) { observed = route },
	})
	t.Cleanup(s.Close)
	request := func(method, path, route string, status int) *httptest.ResponseRecorder {
		t.Helper()
		w := httptest.NewRecorder()
		observed = ""
		s.ServeHTTP(w, httptest.NewRequest(method, "/api/memory/"+path, nil))
		if w.Code != status || observed != route {
			t.Fatalf("%s %s: %d route %q, body %q", method, path, w.Code, observed, w.Body)
		}
		return w
	}
	if id := request("GET", "%34%32", pattern, 200).Body.String(); id != "42" {
		t.Fatalf("decoded ID: %q", id)
	}
	request("GET", "4%2F2", "unmatched", 404)
	if allow := request("PATCH", "42", pattern, 405).Header().Get("Allow"); allow != "GET" {
		t.Fatalf("allowed methods: %q", allow)
	}
	if id := request("GET", "list", pattern, 200).Body.String(); id != "list" {
		t.Fatalf("parameter fallback: %q", id)
	}
	if result := request("POST", "list", "/api/memory/list", 200).Body.String(); result != "listing" {
		t.Fatalf("static dispatch: %q", result)
	}
}

type closedStream struct{ *httptest.ResponseRecorder }

func (closedStream) Write([]byte) (int, error) { return 0, io.ErrClosedPipe }

func TestCompressedStreamReturnsWriteErrorWhenFlushingBufferedPrefix(t *testing.T) {
	s := New(Options{Register: func(r *Router) {
		r.HandleFunc("GET", "/stream", func(w http.ResponseWriter, r *http.Request) {
			if _, err := io.WriteString(w, "first line\n"); err != nil {
				t.Fatalf("buffering: %v", err)
			}
			var err error
			if r.URL.Query().Has("flush") {
				err = http.NewResponseController(w).Flush()
			} else {
				_, err = io.WriteString(w, strings.Repeat("x", gzipMinimum))
			}
			if !errors.Is(err, io.ErrClosedPipe) {
				t.Fatalf("lost disconnect: %v", err)
			}
		})
	}})
	t.Cleanup(s.Close)
	for _, path := range []string{"/stream?flush", "/stream"} {
		request := httptest.NewRequest("GET", path, nil)
		request.Header.Set("Accept-Encoding", "gzip")
		w := closedStream{httptest.NewRecorder()}
		s.ServeHTTP(w, request)
		if w.Header().Get("Content-Encoding") != "gzip" || w.Body.Len() != 0 ||
			!strings.HasPrefix(w.Header().Get("Content-Type"), "text/plain") {
			t.Fatalf("%s: headers %v bytes %d", path, w.Header(), w.Body.Len())
		}
	}
}

type limitedTransfers struct{ uploadProbe }

func (f *limitedTransfers) PreflightUpload(_ context.Context, request Upload) (UploadLimit, error) {
	f.preflight++
	if request.SessionID != "second" {
		return UploadLimit{}, errors.New("unexpected store")
	}
	return UploadLimit{MaxBytes: 3, TooLarge: func(_, _ int64) string { return "image over quota" }}, nil
}

func (f *limitedTransfers) ResolveMediaSession(_ context.Context, id string) (MediaReader, error) {
	if id != "second" {
		return nil, errors.New("unexpected store")
	}
	return func(context.Context, MediaID) ([]byte, error) { f.reads++; return nil, nil }, nil
}

func TestIncompleteTransfersRejectBeforeBodyAndCache(t *testing.T) {
	files := &limitedTransfers{}
	s := New(Options{SessionFiles: files})
	t.Cleanup(s.Close)
	const route = "/api/session/media"
	const target = route + "?session_id=first&session_id=second"
	upload := func(path string) *httptest.ResponseRecorder {
		t.Helper()
		req := httptest.NewRequest("POST", path, forbiddenRead{t})
		req.ContentLength = 4
		w := httptest.NewRecorder()
		s.ServeHTTP(w, req)
		if w.Header().Get("Connection") != "close" {
			t.Fatal("connection retained unread body")
		}
		return w
	}
	requireJSONTransportError(t, upload(route), 422, "Field required: session_id")
	requireJSONTransportError(t, upload(target), 400, "image over quota")
	read := func(path string) *httptest.ResponseRecorder {
		t.Helper()
		w := httptest.NewRecorder()
		s.ServeHTTP(w, httptest.NewRequest("GET", path, nil))
		if w.Header().Get("Cache-Control") != "" || w.Header().Get("ETag") != "" {
			t.Fatal("failed read marked cacheable")
		}
		return w
	}
	requireJSONTransportError(t, read(target), 422, "Field required: media_id")
	requireJSONTransportError(t, read(target+"&media_id="+strings.Repeat("a", 64)), 404, "media not found")
	if files.preflight != 1 || files.reads != 1 || files.commits != 0 {
		t.Fatalf("unexpected store activity: %+v", files)
	}
}

func TestTerminalCreateCannotFallBackToUnboundWorkspace(t *testing.T) {
	t.Setenv("HOME", t.TempDir())
	terms := terminal.New(nil)
	t.Cleanup(terms.Shutdown)
	_, server := testServer(t, Options{Terminals: terms})
	create := server.URL + "/api/terminal/create"
	const prefix = `{"cols":80,"rows":24,"shell":"/bin/sh",`
	if code, data := post(t, create, "", prefix+`"session_id":"bad/id"}`); code != 400 ||
		!strings.Contains(data, "invalid session_id") {
		t.Fatalf("invalid session: %d %s", code, data)
	}
	if code, data := post(t, create, "", prefix+`"session_id":"unbound","cwd":"~"}`); code != 404 ||
		!strings.Contains(data, "session not found") {
		t.Fatalf("missing workspace: %d %s", code, data)
	}
	if code, data := post(t, create, "", prefix+`"cwd":""}`); code != 400 ||
		!strings.Contains(data, "cwd must be a directory") {
		t.Fatalf("empty workspace: %d %s", code, data)
	}
	if got := terms.List(); len(got) != 0 {
		t.Fatalf("rejected requests left shells: %+v", got)
	}
}
