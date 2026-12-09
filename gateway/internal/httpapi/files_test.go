package httpapi

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

type uploadProbe struct {
	preflight int
	commits   int
	reads     int
}

func (p *uploadProbe) PreflightUpload(_ context.Context, upload Upload) (UploadLimit, error) {
	p.preflight++
	if upload.SessionID != "here" {
		return UploadLimit{}, &Error{Status: 404, Detail: "session not found"}
	}
	if upload.Name == nil || *upload.Name == "" {
		return UploadLimit{}, &Error{Status: 400, Detail: "file name is required"}
	}
	return UploadLimit{MaxBytes: 4}, nil
}
func (p *uploadProbe) UploadFile(_ context.Context, upload Upload, body []byte) (FileRef, error) {
	p.commits++
	return FileRef{Name: *upload.Name, Bytes: int64(len(body))}, nil
}
func (*uploadProbe) UploadMedia(context.Context, Upload, []byte) (MediaRef, error) {
	panic("unexpected media upload")
}
func (p *uploadProbe) ResolveMediaSession(_ context.Context, sid string) (MediaReader, error) {
	if sid == "archive" {
		return nil, &Error{Status: 404, Code: "session_archived", Detail: "archived"}
	}
	if sid != "here" {
		return nil, &Error{Status: 404, Detail: "session not found"}
	}
	return func(_ context.Context, id MediaID) ([]byte, error) {
		p.reads++
		return []byte("GIF89atest"), nil
	}, nil
}

type forbiddenRead struct{ t *testing.T }

func (r forbiddenRead) Read([]byte) (int, error) {
	r.t.Error("upload preflight touched request body")
	return 0, io.EOF
}

func TestUploadPreflightAndByteLimit(t *testing.T) {
	app := &uploadProbe{}
	s := New(Options{SessionFiles: app})
	for _, c := range []struct {
		sid     string
		length  int64
		input   io.Reader
		want    int
		commits int
	}{
		{"missing", 100, forbiddenRead{t}, 404, 0},
		{"here", 100, forbiddenRead{t}, 400, 0},
		{"here", -1, strings.NewReader("12345"), 400, 0},
		{"here", 4, strings.NewReader("1234"), 200, 1},
	} {
		req := httptest.NewRequest(http.MethodPost, "/api/session/files?session_id="+c.sid+"&name=abc", c.input)
		req.ContentLength = c.length
		res := httptest.NewRecorder()
		s.ServeHTTP(res, req)
		if res.Code != c.want || app.commits != c.commits {
			t.Fatalf("upload %s %d: got status %d commits %d body %s", c.sid, c.length, res.Code, app.commits, res.Body)
		}
	}
	if app.preflight != 4 {
		t.Fatalf("preflight count %d", app.preflight)
	}
	id := strings.Repeat("a", 64)
	r := httptest.NewRequest(http.MethodGet, "/api/session/media?session_id=here&media_id="+id, nil)
	w := httptest.NewRecorder()
	s.ServeHTTP(w, r)
	if w.Code != 200 || w.Header().Get("ETag") != `"`+id+`"` || w.Header().Get("Content-Type") != "image/gif" || w.Body.String() != "GIF89atest" {
		t.Fatalf("media %d: %v %s", w.Code, w.Header(), w.Body.String())
	}
}

func TestUploadPreflightRejectsWithoutHTTP11Body(t *testing.T) {
	app := &uploadProbe{}
	_, server := testServer(t, Options{SessionFiles: app})
	address := strings.TrimPrefix(server.URL, "http://")
	for _, tc := range []struct {
		sid, name string
		status    int
	}{{"unknown", "name", 404}, {"here", "", 400}, {"here", "name", 400}} {
		conn, err := net.DialTimeout("tcp", address, time.Second)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { conn.Close() })
		_ = conn.SetDeadline(time.Now().Add(2 * time.Second))
		if _, err := fmt.Fprintf(conn, "POST /api/session/files?session_id=%s&name=%s HTTP/1.1\r\nHost: %s\r\nContent-Length: 17\r\n\r\n", tc.sid, tc.name, address); err != nil {
			t.Fatal(err)
		}
		response, err := http.ReadResponse(bufio.NewReader(conn), nil)
		if err != nil {
			t.Fatal(err)
		}
		response.Body.Close()
		conn.Close()
		if response.StatusCode != tc.status || !response.Close {
			t.Fatalf("awaiting response with unsent request body: got %s, close=%t", response.Status, response.Close)
		}
	}
}

func TestReadMediaChecksSessionBeforeValidatedID(t *testing.T) {
	app := &uploadProbe{}
	s := New(Options{SessionFiles: app})
	for sid, code := range map[string]string{"missing": "not_found", "archive": "session_archived", "here": "not_found"} {
		w := httptest.NewRecorder()
		s.ServeHTTP(w, httptest.NewRequest("GET", "/api/session/media?session_id="+sid+"&media_id=invalid", nil))
		var got Error
		if json.Unmarshal(w.Body.Bytes(), &got) != nil || w.Code != 404 || got.Code != code {
			t.Fatalf("read session %s with invalid media ID: %d %s", sid, w.Code, w.Body)
		}
		if sid == "missing" && got.Detail != "session not found" || sid == "here" && got.Detail != "media not found" {
			t.Fatalf("error priority: %+v", got)
		}
	}
	if app.reads != 0 {
		t.Fatal("storage received an invalid media ID")
	}
}
