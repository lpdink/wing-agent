package httpapi

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

type uploadProbe struct {
	preflight int
	commits   int
}

func (p *uploadProbe) PreflightUpload(_ context.Context, upload Upload) (UploadLimit, error) {
	p.preflight++
	if upload.SessionID != "here" {
		return UploadLimit{}, &Error{Status: 404, Detail: "session not found"}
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
func (*uploadProbe) ReadMedia(_ context.Context, sid, id string) ([]byte, error) {
	if sid != "here" {
		return nil, &Error{Status: 404, Detail: "session not found"}
	}
	if ValidMediaID(id) {
		return []byte("GIF89atest"), nil
	}
	return nil, nil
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
