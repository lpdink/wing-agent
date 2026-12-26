package httpapi

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"mime"
	"mime/multipart"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestCoverageWorkspaceRangeContract(t *testing.T) {
	path := filepath.Join(t.TempDir(), "中文 file.md")
	const contents = "0123456789"
	if err := os.WriteFile(path, []byte(contents), 0o600); err != nil {
		t.Fatal(err)
	}
	router := New(Options{})
	t.Cleanup(router.Close)
	get := func(rangeValue, ifRange string) *httptest.ResponseRecorder {
		t.Helper()
		request := httptest.NewRequest(http.MethodGet, "/api/workspace/read?path="+url.QueryEscape(path), nil)
		request.Header.Set("Range", rangeValue)
		request.Header.Set("If-Range", ifRange)
		response := httptest.NewRecorder()
		router.ServeHTTP(response, request)
		return response
	}
	plain := get("", "")
	etag := plain.Header().Get("ETag")
	if etag == "" || plain.Header().Get("Content-Disposition") != "inline; filename*=utf-8''%E4%B8%AD%E6%96%87%20file.md" || plain.Header().Get("Content-Type") != "text/markdown; charset=utf-8" {
		t.Fatalf("workspace file metadata: %v", plain.Header())
	}
	for _, test := range []struct {
		name, header, ifRange, body, contentRange string
		status                                    int
	}{
		{"missing unit separator", "not-a-range", "", "Malformed range header", "", 400},
		{"wrong unit", "items=0-3", "", "Only support bytes range", "", 400},
		{"empty specification", "bytes=-,", "", "Range header: range must be requested", "", 400},
		{"invalid start", "bytes=bad-3", "", "Range header: range must be requested", "", 400},
		{"invalid end", "bytes=0-no", "", "Range header: range must be requested", "", 400},
		{"reversed", "bytes=4-2", "", "Range header: start must be less than end", "", 400},
		{"zero suffix", "bytes=-0", "", "", "bytes */10", 416},
		{"suffix", "bytes=-3", "", "789", "bytes 7-9/10", 206},
		{"oversized suffix", "bytes=-99999999999999999999", "", contents, "bytes 0-9/10", 206},
		{"partly malformed", "bytes=-bad,4-5", "", "45", "bytes 4-5/10", 206},
		{"touching parts", "bytes=4-5,2-3,3-4", "", "2345", "bytes 2-5/10", 206},
		{"too many parts", "bytes=" + strings.Repeat("0-0,", 100) + "0-0", "", contents, "", 200},
		{"stale etag", "bytes=0-1", `"outdated"`, contents, "", 200},
		{"current etag", "bytes=0-1", etag, "01", "bytes 0-1/10", 206},
		{"current date", "bytes=0-1", plain.Header().Get("Last-Modified"), "01", "bytes 0-1/10", 206},
	} {
		t.Run(test.name, func(t *testing.T) {
			response := get(test.header, test.ifRange)
			if response.Code != test.status || response.Body.String() != test.body || response.Header().Get("Content-Range") != test.contentRange {
				t.Fatalf("range response = %d, %q, %v", response.Code, response.Body, response.Header())
			}
		})
	}
	separated := get("bytes=7-8,1-2", "")
	mediaType, params, err := mime.ParseMediaType(separated.Header().Get("Content-Type"))
	if err != nil || separated.Code != http.StatusPartialContent || mediaType != "multipart/byteranges" {
		t.Fatalf("multipart response: %d, %v, %v", separated.Code, separated.Header(), err)
	}
	parts := multipart.NewReader(separated.Body, params["boundary"])
	for _, start := range []int{1, 7} {
		part, err := parts.NextPart()
		if err != nil {
			t.Fatal(err)
		}
		body, err := io.ReadAll(part)
		if err != nil || string(body) != contents[start:start+2] || part.Header.Get("Content-Range") != fmt.Sprintf("bytes %d-%d/10", start, start+1) {
			t.Fatalf("part %d = %s, %v, %v", start, body, part.Header, err)
		}
	}
	if _, err := parts.NextPart(); err != io.EOF {
		t.Fatalf("expected exactly two multipart ranges, got %v", err)
	}
}

func TestCoverageJSONUnicodeFieldPaths(t *testing.T) {
	for _, test := range []struct{ input, field string }{
		{`{"message":{"media":[{"name":"valid"},{"name":"\ud800"}]}}`, "message.media[1].name"},
		{`{"message":"\udc00"}`, "message"},
		{`{"message":"\ud800\u0041"}`, "message"},
		{`{"message":"raw` + "\xff" + `"}`, "message"},
		{`"\ud800"`, "input"},
		{`{"message":"\ud83d\ude00 is paired and \\ud800 is literal"}`, ""},
	} {
		if got := unicodeField(json.RawMessage(test.input), ""); got != test.field {
			t.Errorf("unicode field for %q = %q, want %q", test.input, got, test.field)
		}
	}
}

type admissionWireSessions struct {
	wireSessions
	checked []string
}

func (s *admissionWireSessions) CheckMessageSession(_ context.Context, id string) error {
	s.checked = append(s.checked, id)
	if id == "unknown" {
		return &Error{Status: 404, Detail: "session not found"}
	}
	return nil
}

func TestCoverageHTTPAdmissionSharedErrors(t *testing.T) {
	posted := make(chan Message, 1)
	sessions := &admissionWireSessions{wireSessions: wireSessions{posted: posted}}
	server := New(Options{Sessions: sessions})
	t.Cleanup(server.Close)
	for _, fixture := range []struct {
		method, path, body, client, detail, code string
		status                                   int
	}{
		{"GET", "/api/session/send", "", "", "Method Not Allowed", "method_not_allowed", 405},
		{"POST", "/api/session/send", "null", "", "Input should be a valid dictionary or object to extract fields from", "validation_error", 422},
		{"POST", "/api/session/send", "[]", "", "Input should be a valid dictionary or object to extract fields from", "validation_error", 422},
		{"POST", "/api/session/send", "", "", "Field required", "validation_error", 422},
		{"POST", "/api/session/send", `{"session_id":`, "", "JSON decode error", "validation_error", 422},
		{"POST", "/api/session/send", `{"session_id":7}`, "", "Input should be a valid string; Field required", "validation_error", 422},
		{"POST", "/api/session/send", `{"content":"hello"}`, "", "Field required", "validation_error", 422},
		{"POST", "/api/session/send", `{"session_id":"s","content":null}`, "", "Input should be a valid string", "validation_error", 422},
		{"POST", "/api/session/send", `{"session_id":"unknown","content":"hello","request_id":""}`, "", "session not found", "not_found", 404},
		{"POST", "/api/session/send", `{"session_id":"s","content":"hello","request_id":""}`, "", "request_id must be 1–64 ASCII letters, digits, underscores or hyphens", "bad_request", 400},
		{"POST", "/api/session/send", `{"session_id":"s","content":"\ud800"}`, "", "message content must be UTF-8 encodable (lone surrogates are not valid UTF-8)", "bad_request", 400},
		{"POST", "/api/session/subscribe", `{"session_id":"s"}`, "", "missing X-Client-Id header", "bad_request", 400},
		{"POST", "/api/session/subscribe", `{"session_id":"s"}`, "offline", "client not connected", "bad_request", 400},
		{"POST", "/api/session/subscribe", `{"session_id":"s","replay":null}`, "", "missing X-Client-Id header", "bad_request", 400},
		{"POST", "/api/session/subscribe", `{"session_id":"s","replay":null}`, "offline", "Input should be a valid boolean", "validation_error", 422},
		{"POST", "/api/session/subscribe", `{"session_id":`, "", "JSON decode error", "validation_error", 422},
		{"POST", "/api/session/subscribe", `{"session_id":3,"replay":null}`, "offline", "Input should be a valid string; Input should be a valid boolean", "validation_error", 422},
		{"GET", "/api/workspace/list", "", "", "Field required", "validation_error", 422},
		{"GET", "/api/workspace/stat", "", "", "Field required", "validation_error", 422},
		{"GET", "/api/workspace/read", "", "", "Field required", "validation_error", 422},
		{"GET", "/api/workspace/list?path=/&offset=bad", "", "", "Input should be a valid integer, unable to parse string as an integer", "validation_error", 422},
		{"GET", "/api/workspace/list?path=/&limit=0", "", "", "Input should be greater than or equal to 1", "validation_error", 422},
		{"GET", "/api/workspace/list?offset=bad&limit=1001", "", "", "Field required; Input should be a valid integer, unable to parse string as an integer; Input should be less than or equal to 1000", "validation_error", 422},
		{"GET", "/api/workspace/list?path=/&offset=-1&limit=bad", "", "", "Input should be greater than or equal to 0; Input should be a valid integer, unable to parse string as an integer", "validation_error", 422},
	} {
		request := httptest.NewRequest(fixture.method, fixture.path, strings.NewReader(fixture.body))
		request.Header.Set("Content-Type", "application/json")
		if fixture.client != "" {
			request.Header.Set("X-Client-Id", fixture.client)
		}
		response := httptest.NewRecorder()
		server.ServeHTTP(response, request)
		var errBody Error
		if err := json.Unmarshal(response.Body.Bytes(), &errBody); err != nil || response.Code != fixture.status || errBody.Detail != fixture.detail || errBody.Code != fixture.code {
			t.Errorf("%s %s %q: status=%d body=%s, want %d %q %q", fixture.method, fixture.path, fixture.body, response.Code, response.Body, fixture.status, fixture.code, fixture.detail)
		}
		if fixture.status == http.StatusMethodNotAllowed && response.Header().Get("Allow") != "POST" {
			t.Errorf("missing POST from Allow: %v", response.Header())
		}
	}
	if len(posted) != 0 {
		t.Fatal("invalid HTTP input reached admission")
	}
	request := httptest.NewRequest("POST", "/api/session/send", strings.NewReader(`{"session_id":"s","content":"hello","request_id":"valid"}`))
	request.Header.Set("Content-Type", "application/json")
	server.ServeHTTP(httptest.NewRecorder(), request)
	if len(posted) != 1 || (<-posted).RequestID != "valid" {
		t.Fatal("valid HTTP request did not reach Post")
	}
	if !slices.Equal(sessions.checked, []string{"unknown", "s"}) {
		t.Fatalf("unexpected read-only session checks: %v", sessions.checked)
	}
}
