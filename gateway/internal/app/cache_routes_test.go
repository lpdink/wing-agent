package app

import (
	"path/filepath"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/cacheledger"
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
		got, problem := cacheLimit(test.query)
		if got != test.want || (problem == "") != (test.want != 0) {
			t.Errorf("cacheLimit(%q) = %d, %q, want %d", test.query, got, problem, test.want)
		}
	}
}
