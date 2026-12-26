package httpapi

import (
	"compress/gzip"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
)

func TestGzipStreamingAndEncodedResponses(t *testing.T) {
	plain := strings.Repeat("streaming body\n", 200)
	_, server := testServer(t, Options{Register: func(router *Router) {
		router.HandleFunc(http.MethodGet, "/stream", func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("Content-Type", "text/plain")
			_, _ = io.WriteString(w, plain[:10])
			if err := http.NewResponseController(w).Flush(); err != nil {
				t.Error(err)
			}
			_, _ = io.WriteString(w, plain[10:])
		})
		router.HandleFunc(http.MethodGet, "/packed", func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("Content-Encoding", "br")
			w.Header().Set("Content-Length", strconv.Itoa(len(plain)))
			_, _ = io.WriteString(w, plain)
		})
	}})
	for _, path := range []string{"/stream", "/packed"} {
		req, err := http.NewRequest(http.MethodGet, server.URL+path, nil)
		if err != nil {
			t.Fatal(err)
		}
		req.Header.Set("Accept-Encoding", "gzip")
		res, err := server.Client().Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer res.Body.Close()
		var reader io.Reader = res.Body
		if path == "/stream" {
			if res.Header.Get("Content-Encoding") != "gzip" || res.Header.Get("Vary") != "Accept-Encoding" || res.ContentLength != -1 {
				t.Fatalf("stream response headers %v", res.Header)
			}
			zip, err := gzip.NewReader(res.Body)
			if err != nil {
				t.Fatal(err)
			}
			defer zip.Close()
			reader = zip
		} else if res.Header.Get("Content-Encoding") != "br" || res.Header.Get("Vary") != "" || res.ContentLength != int64(len(plain)) {
			t.Fatalf("upstream encoded response headers %v", res.Header)
		}
		if body, err := io.ReadAll(reader); err != nil || string(body) != plain {
			t.Fatalf("%s: received %d bytes, err %v", path, len(body), err)
		}
	}
}

func TestWebSocketOriginPolicy(t *testing.T) {
	for _, tt := range []struct {
		origin string
		allow  []string
		ok     bool
	}{
		{"https://external.example", nil, false},
		{"http://gateway.example:3000", nil, true},
		{"http://gateway.example", nil, false},
		{"http://[::1]:3333", nil, true},
		{"http://user@localhost", nil, false},
		{"http://localhost/path", nil, false},
		{"https://allowed.example", []string{"https://allowed.example"}, true},
		{"null", []string{"*"}, true},
	} {
		r := httptest.NewRequest(http.MethodGet, "http://gateway.example:3000/ws", nil)
		r.Header.Set("Origin", tt.origin)
		if actual := WebSocketOriginAllowed(r, tt.allow); actual != tt.ok {
			t.Errorf("origin %q, allowlist %v: allowed %v, want %v", tt.origin, tt.allow, actual, tt.ok)
		}
	}
}
