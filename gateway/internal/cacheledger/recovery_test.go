package cacheledger

import (
	"bytes"
	"log/slog"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
)

func TestReportUsesHistoryOutsideLimitToExplainCompaction(t *testing.T) {
	ctx := t.Context()
	ledger := testLedger(t)
	first := cache.Text("history:0", "a", nil)
	original := cache.Text("history:1", "bcd", nil)
	summary := cache.Text("history:1", "summary", nil)
	main := Call{SessionID: "branch", Purpose: "main", Prompt: 1000, Segments: []cache.Segment{first, original}}
	compact := Call{SessionID: main.SessionID, Purpose: "compact", Prompt: 200, Segments: []cache.Segment{first, summary}}
	base := time.Date(2026, 1, 4, 12, 0, 0, 0, time.UTC)
	ledger.recordAt(ctx, main, base)
	ledger.recordAt(ctx, compact, base.Add(time.Minute))
	// Returning to the pre-compaction prefix finds an older matching reference.
	if back := ledger.recordAt(ctx, main, base.Add(2*time.Minute)); back.Verdict != prefixBroken || back.Expected != nil || back.Diverged != original.Label {
		t.Fatalf("return to original = %+v", back)
	}
	main.Segments = append(main.Segments, cache.Text("history:2", "followup", nil))
	main.Prompt, main.Cached = 1200, 900
	if next := ledger.recordAt(ctx, main, base.Add(3*time.Minute)); next.Verdict != granular || next.Expected == nil || *next.Expected != 1000 {
		t.Fatalf("continuation = %+v", next)
	}
	report := ledger.Report(ctx, main.SessionID, main.SessionID, 1)
	// Only the last call incurs debt, 100 tokens across 3400 prompt tokens.
	if len(report.Calls) != 1 || report.Calls[0].Verdict != granular || len(report.Forks) != 1 ||
		report.Summary.Calls != 4 || report.Summary.ProviderDebtRate == nil || *report.Summary.ProviderDebtRate != "0.029412" {
		t.Fatalf("limited report = %+v", report)
	}
	fork := report.Forks[0]
	if fork.Blame != "compact" || fork.Avoidable == nil || *fork.Avoidable || fork.TokensLost == nil || *fork.TokensLost != 750 ||
		fork.Kind != "modify" || fork.Index != 1 || fork.SegmentsAffected != 1 {
		t.Fatalf("compaction fork = %+v", fork)
	}
	if fork.Detail.SHABefore == nil || *fork.Detail.SHABefore != summary.SHA ||
		fork.Detail.SHAAfter == nil || *fork.Detail.SHAAfter != original.SHA {
		t.Fatalf("wrong compaction sides: %+v", fork.Detail)
	}
}

func TestFailedClearPreservesCallAndSourceForRemoval(t *testing.T) {
	ctx := t.Context()
	ledger := testLedger(t)
	var logs bytes.Buffer
	ledger.log = slog.New(slog.NewTextHandler(&logs, nil))
	size, mtime := int64(97), "2026-02-03T09:00:00"
	source := &cache.Source{Path: "/rules/门禁.md", Size: &size, MTime: &mtime}
	rule := cache.Text("rules:"+source.Path, "test", source)
	base := cache.Text(cache.SystemBase, "base", nil)
	call := Call{SessionID: "edited", Prompt: 900, Segments: []cache.Segment{base, rule}}
	ledger.Record(ctx, call)
	report := func() Report { return ledger.Report(ctx, call.SessionID, call.SessionID, MaxCalls) }
	before := report()
	if len(before.Calls) != 1 {
		t.Fatalf("seed report = %+v", before)
	}
	executeSQL(t, ledger, `CREATE TRIGGER keep_head BEFORE DELETE ON cache_head BEGIN SELECT RAISE(ABORT,'cannot delete'); END`)
	ledger.Clear(ctx, call.SessionID)
	if got := report(); !reflect.DeepEqual(got, before) || !strings.Contains(logs.String(), "cannot delete") {
		t.Fatalf("failed clear: %+v, log %s", got, &logs)
	}
	call.Segments = call.Segments[:1]
	if removed := ledger.Record(ctx, call); removed.Verdict != prefixBroken || removed.Diverged != rule.Label {
		t.Fatalf("removal = %+v", removed)
	}
	after := report()
	if len(after.Forks) != 1 || after.Forks[0].Kind != "remove" || after.Forks[0].Blame != "external" {
		t.Fatalf("removal report = %+v", after)
	}
	want := ForkDetail{Path: &source.Path, Size: &size, MTime: &mtime, SHABefore: &rule.SHA, RefTS: &before.Calls[0].TS}
	if !reflect.DeepEqual(after.Forks[0].Detail, want) {
		t.Fatalf("lost source on removal: %+v", after.Forks[0].Detail)
	}
	executeSQL(t, ledger, `DROP TRIGGER keep_head`)
	ledger.Clear(ctx, call.SessionID)
	if got := report(); got.Summary.Calls != 0 || len(got.Forks) != 0 {
		t.Fatalf("clear retry = %+v", got)
	}
	call.Purpose = "aside:btw"
	if leaf := ledger.Record(ctx, call); leaf != (Attribution{}) {
		t.Fatalf("aside found a stale head: %+v", leaf)
	}
}

func TestUnreadableCacheWindowCannotAdvanceTheHead(t *testing.T) {
	ctx := t.Context()
	ledger := testLedger(t)
	var logs bytes.Buffer
	ledger.log = slog.New(slog.NewTextHandler(&logs, nil))
	original := cache.Text("tools:Read", "original", nil)
	call := Call{SessionID: "session", Prompt: 1200, Segments: []cache.Segment{original}}
	if start := ledger.Record(ctx, call); start.Verdict != cold {
		t.Fatalf("initial call = %+v", start)
	}
	executeSQL(t, ledger, `ALTER TABLE cache_call RENAME TO unavailable`)
	call.Segments[0] = cache.Text("tools:Read", "not committed", nil)
	if got := ledger.Record(ctx, call); got != (Attribution{}) {
		t.Fatalf("unavailable ledger returned %+v", got)
	}
	report := ledger.Report(ctx, call.SessionID, "alias", MaxCalls)
	if report.SessionID != "alias" || report.Calls == nil || len(report.Calls) != 0 ||
		report.Summary.Calls != 0 || !strings.Contains(logs.String(), "read cache report") {
		t.Fatalf("degraded report = %+v, logs %s", report, &logs)
	}
	executeSQL(t, ledger, `ALTER TABLE unavailable RENAME TO cache_call`)
	call.Segments = []cache.Segment{cache.Text("tools:Write", "added", nil), original}
	ledger.Record(ctx, call)
	recovered := ledger.Report(ctx, call.SessionID, "alias", MaxCalls)
	if recovered.Summary.Calls != 2 || len(recovered.Forks) != 1 {
		t.Fatalf("after repair: %+v", recovered)
	}
	fork := recovered.Forks[0]
	if fork.Blame != "tools" || fork.Kind != "insert" || fork.Label != "tools:Write" ||
		fork.Detail.SHABefore == nil || *fork.Detail.SHABefore != original.SHA {
		t.Fatalf("wrong source after repair: %+v", fork)
	}
}
