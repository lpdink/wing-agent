package app

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/cacheledger"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

func TestCacheObserverRejectsOversizedPromptAndCachedCounts(t *testing.T) {
	ctx := t.Context()
	db, err := sqlite.Open(ctx, filepath.Join(t.TempDir(), "wing.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = db.Close() }()
	ledger := cacheledger.New(db, nil)
	observe := cacheObserver(ledger)
	first := provider.TextSegment("system:base", "base", nil)
	other := provider.TextSegment("system:base", "other", nil)
	call := turn.CacheCall{SessionID: "test", Segments: []provider.CacheSegment{first}}
	call.Usage.SetTokenCounts("9007199254740993", "9223372036854775808", "0")
	if got := observe(ctx, call); got.Verdict != "cold" {
		t.Fatalf("valid prompt with oversized completion: %+v", got)
	}

	call.Segments = []provider.CacheSegment{other}
	call.Usage.SetTokenCounts("9223372036854775808", "10", "42")
	if got := observe(ctx, call); got != (turn.CacheAttribution{}) {
		t.Fatalf("oversized prompt attribution: %+v", got)
	}
	call.Usage.SetTokenCounts("9007199254740994", "10", "9223372036854775808")
	if got := observe(ctx, call); got != (turn.CacheAttribution{}) {
		t.Fatalf("oversized cached attribution: %+v", got)
	}

	call.Segments = []provider.CacheSegment{first, provider.TextSegment("history:next:user", "next", nil)}
	call.Usage.SetTokenCounts("9007199254740994", "10", "9007199254740993")
	if got := observe(ctx, call); got.Verdict != "hit" || got.Expected == nil || *got.Expected != 9007199254740993 || got.Diverged != "" {
		t.Fatalf("attribution after skipped observations: %+v", got)
	}
	report := ledger.Report(ctx, "test", "test", cacheledger.DefaultLimit)
	if report.Summary.Calls != 2 || len(report.Forks) != 0 || report.Calls[1].Prompt != 9007199254740993 ||
		report.Calls[0].Cached != 9007199254740993 {
		t.Fatalf("report = %+v", report)
	}
}

func TestCacheLimitQuery(t *testing.T) {
	for _, test := range []struct {
		query string
		want  int
	}{
		{query: "1", want: 1}, {query: "200", want: 200}, {query: " +1_0.00 ", want: 10},
		{query: ""}, {query: "0"}, {query: "201"}, {query: "1.001"}, {query: "1e0"},
	} {
		got, problem := httpapi.QueryInt(test.query, 1, cacheledger.MaxCalls)
		if got != test.want || (problem == "") != (test.want != 0) {
			t.Errorf("QueryInt(%q) = %d, %q, want %d", test.query, got, problem, test.want)
		}
	}
}

func TestCacheRoutePreservesRawQueryValues(t *testing.T) {
	db, err := sqlite.Open(t.Context(), filepath.Join(t.TempDir(), "wing.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = db.Close() }()
	ledger := cacheledger.New(db, nil)
	ledger.Record(t.Context(), cacheledger.Call{SessionID: "a;b", Prompt: 10, Segments: []provider.CacheSegment{provider.TextSegment("system:base", "base", nil)}})
	var router httpapi.Router
	registerCacheRoutes(&router, ledger, func(_ context.Context, id string) (string, error) { return id, nil })

	const malformed = "Input should be a valid integer, unable to parse string as an integer"
	for _, test := range []struct {
		query, id, detail string
		calls             int
	}{
		{query: "session_id=a;b", id: "a;b", calls: 1},
		{query: "session_id=a%3Bb", id: "a;b", calls: 1},
		{query: "session_id=a%ZZ%3Bb", id: "a%ZZ;b"},
		{query: "session_id=%E2%82", id: "�"},
		{query: "session_id=a;b&limit=%ZZ&limit=1", id: "a;b", calls: 1},
		{query: "session_id=a;b&limit=1;2", detail: malformed},
		{query: "session_id=a;b&limit=%ZZ", detail: malformed},
		{query: "session_id=a;b&limit=2&limit=1;2", detail: malformed},
		{query: "limit=%ZZ", detail: "Field required; " + malformed},
		{query: "session_id=a;b&limit=" + strings.Repeat("9", 4300), detail: "Input should be less than or equal to 200"},
		{query: "session_id=a;b&limit=" + strings.Repeat("9", 4301), detail: "Unable to parse input string as an integer, exceeded maximum size"},
	} {
		request := httptest.NewRequest(http.MethodGet, "/api/session/cache?"+test.query, nil)
		result := httptest.NewRecorder()
		router.ServeHTTP(result, request)
		var body struct {
			SessionID string            `json:"session_id"`
			Calls     []json.RawMessage `json:"calls"`
			Error     string            `json:"error"`
			Detail    string            `json:"detail"`
		}
		if err := json.Unmarshal(result.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		if test.detail != "" {
			if result.Code != http.StatusUnprocessableEntity || body.Error != "validation_error" || body.Detail != test.detail {
				t.Errorf("invalid query returned %d %s, want 422 %q", result.Code, result.Body, test.detail)
			}
		} else if result.Code != http.StatusOK || body.SessionID != test.id || len(body.Calls) != test.calls {
			t.Errorf("query %q returned %d %s, want 200, session %q, %d calls", test.query, result.Code, result.Body, test.id, test.calls)
		}
	}
}
