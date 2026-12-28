package cacheledger

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"math"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

func testLedger(t *testing.T) *Ledger {
	t.Helper()
	db, err := sqlite.Open(t.Context(), filepath.Join(t.TempDir(), "wing.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	return New(db, nil)
}

func executeSQL(t *testing.T, ledger *Ledger, sql string, args ...any) {
	t.Helper()
	if err := ledger.db.WithConn(t.Context(), 0, func(q *sqlite.Queries) error {
		_, err := q.ExecContext(t.Context(), sql, args...)
		return err
	}); err != nil {
		t.Fatal(err)
	}
}

func TestRecordRollsBackWhenHeadWriteFails(t *testing.T) {
	ledger := testLedger(t)
	call := Call{SessionID: "session", Prompt: 1000, Segments: []cache.Segment{cache.Text("first", "part", nil)}}
	if got := ledger.Record(t.Context(), call); got.Verdict != cold {
		t.Fatalf("first attribution = %+v", got)
	}
	executeSQL(t, ledger, `CREATE TRIGGER reject_head BEFORE UPDATE ON cache_head BEGIN SELECT RAISE(ABORT, 'forced'); END`)
	call.Segments = append(call.Segments, cache.Text("second", "part", nil))
	call.Cached = 1000
	if got := ledger.Record(t.Context(), call); got != (Attribution{}) {
		t.Fatalf("uncommitted attribution = %+v", got)
	}
	report := ledger.Report(t.Context(), "session", "alias", MaxCalls)
	if report.SessionID != "alias" || report.Summary.Calls != 1 || report.Calls[0].Fingerprint != cache.Fingerprint(call.Segments[:1]) {
		t.Fatalf("after rollback: %+v", report)
	}
	executeSQL(t, ledger, `DROP TRIGGER reject_head`)
	if got := ledger.Record(t.Context(), call); got.Verdict != hit || got.Expected == nil || *got.Expected != 1000 {
		t.Fatalf("retry attribution = %+v", got)
	}
	ledger.Clear(t.Context(), "session")
	if got := ledger.Record(t.Context(), call); got.Verdict != cold {
		t.Fatalf("fresh session attribution = %+v", got)
	}
}

func TestDamagedHeadIsReplacedAndWeakTypesAreIsolated(t *testing.T) {
	ledger := testLedger(t)
	call := Call{SessionID: "session", Prompt: 1000,
		Segments: []cache.Segment{cache.Text("first", "part", nil), cache.Text("second", "old", nil)}}
	ledger.Record(t.Context(), call)
	executeSQL(t, ledger, `UPDATE cache_head SET segments = X'017BAD' WHERE session_id = ?`, call.SessionID)
	call.Segments[1] = cache.Text("second", "new", nil)
	if got := ledger.Record(t.Context(), call); got.Verdict != prefixBroken || got.Diverged != "" {
		t.Fatalf("attribution with damaged head = %+v", got)
	}
	call.Segments[1] = cache.Text("second", "newer", nil)
	if got := ledger.Record(t.Context(), call); got.Verdict != prefixBroken || got.Diverged != "second" {
		t.Fatalf("attribution with replaced head = %+v", got)
	}
	executeSQL(t, ledger, `UPDATE cache_call SET prompt = 'wrong' WHERE id = 1`)
	executeSQL(t, ledger, `UPDATE cache_call SET fork_index = 'wrong', model = X'FF' WHERE id = 3`)
	report := ledger.Report(t.Context(), call.SessionID, call.SessionID, MaxCalls)
	if report.Summary.Calls != 2 || len(report.Forks) != 0 || report.Calls[0].Model != "" {
		t.Fatalf("report with corrupt rows = %+v", report)
	}
}

func TestReferenceExpiryAndExactAggregate(t *testing.T) {
	ledger := testLedger(t)
	base := time.Date(2026, 12, 9, 12, 0, 0, 0, time.UTC)
	call := Call{SessionID: "session", Prompt: math.MaxInt64, Cached: math.MaxInt64,
		Segments: []cache.Segment{cache.Text(cache.SystemBase, "base", nil)}}
	first := ledger.recordAt(t.Context(), call, base)
	expired := ledger.recordAt(t.Context(), call, base.Add(72*time.Hour+time.Microsecond))
	fresh := ledger.recordAt(t.Context(), call, base.Add(73*time.Hour))
	if first.Verdict != cold || expired.Verdict != coldExpired || fresh.Verdict != hit || fresh.Expected == nil || *fresh.Expected != math.MaxInt64 {
		t.Fatalf("first = %+v, expired = %+v, fresh = %+v", first, expired, fresh)
	}
	report := ledger.Report(t.Context(), call.SessionID, call.SessionID, 1)
	if report.Summary.PromptTokens != "27670116110564327421" || report.Summary.ActualRate == nil || *report.Summary.ActualRate != "1.0" ||
		report.Summary.Calls != 3 || len(report.Calls) != 1 {
		t.Fatalf("large counts report = %+v", report)
	}
}

func TestRecordCancellationPreservesTheCommittedWindow(t *testing.T) {
	ledger := testLedger(t)
	const id = "session"
	call := Call{SessionID: id, Prompt: 1000, Segments: []cache.Segment{cache.Text("first", "part", nil)}}
	first := ledger.Record(t.Context(), call)
	if first.Verdict != cold {
		t.Fatalf("first attribution = %+v", first)
	}
	fp := cache.Fingerprint(call.Segments)
	readHead := func() []byte {
		t.Helper()
		var blob []byte
		err := ledger.db.WithConn(t.Context(), 0, func(q *sqlite.Queries) error {
			var err error
			blob, err = lookupHead(t.Context(), q, id, fp)
			return err
		})
		if err != nil || len(blob) == 0 {
			t.Fatalf("read committed head: %x, %v", blob, err)
		}
		return blob
	}
	prior := readHead()
	call.Segments = make([]cache.Segment, 10000)

	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	var got Attribution
	if allocs := testing.AllocsPerRun(3, func() { got = ledger.Record(ctx, call) }); allocs != 0 || got != (Attribution{}) {
		t.Fatalf("canceled record allocated %v and returned %+v", allocs, got)
	}

	ready, release := make(chan struct{}), make(chan struct{})
	leased := make(chan error, 1)
	go func() {
		leased <- ledger.db.WithConn(t.Context(), 0, func(*sqlite.Queries) error {
			close(ready)
			<-release
			return nil
		})
	}()
	select {
	case <-ready:
	case err := <-leased:
		t.Fatalf("lease connection: %v", err)
	}
	ctx, cancel = context.WithTimeout(t.Context(), 25*time.Millisecond)
	got = ledger.Record(ctx, call)
	cause := ctx.Err()
	cancel()
	close(release)
	if err := <-leased; err != nil {
		t.Fatal(err)
	}
	if got != (Attribution{}) || !errors.Is(cause, context.DeadlineExceeded) {
		t.Fatalf("record with leased connection returned %+v, context error %v", got, cause)
	}
	if current := readHead(); !bytes.Equal(prior, current) {
		t.Fatal("cancellation changed the committed head bytes")
	}
	if report := ledger.Report(t.Context(), id, id, MaxCalls); report.Summary.Calls != 1 {
		t.Fatalf("cancellation changed the call window: %+v", report)
	}
}

type cancelSnapshotAfter struct {
	context.Context
	checks int
	cancel context.CancelFunc
}

func (c *cancelSnapshotAfter) Err() error {
	c.checks--
	if c.checks == 0 {
		c.cancel()
	}
	return c.Context.Err()
}

func TestSnapshotProcessingObservesCancellation(t *testing.T) {
	segments := make([]cache.Segment, 100)
	for i := range segments {
		segments[i] = cache.Segment{Label: "规则 🐥" + strings.Repeat("a", snapshotChunkSize), SHA: "abcdef"}
	}
	want := cache.Fingerprint(segments)
	if fingerprint, err := cache.FingerprintContext(t.Context(), segments); err != nil || fingerprint != want {
		t.Fatalf("context fingerprint = %q, %v, want %q", fingerprint, err, want)
	}
	blob, err := encodeHead(t.Context(), segments)
	if err != nil {
		t.Fatal(err)
	}
	for label, work := range map[string]func(context.Context) error{
		"fingerprint": func(ctx context.Context) error { _, err := cache.FingerprintContext(ctx, segments); return err },
		"encode":      func(ctx context.Context) error { _, err := encodeHead(ctx, segments); return err },
		"decode":      func(ctx context.Context) error { _, err := decodeHead(ctx, blob, want); return err },
	} {
		t.Run(label, func(t *testing.T) {
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			if err := work(&cancelSnapshotAfter{Context: ctx, checks: 5, cancel: cancel}); !errors.Is(err, context.Canceled) {
				t.Fatalf("work returned %v, want context canceled", err)
			}
		})
	}
}

func TestAsidePreservesReferenceBeyondTheRecentWindow(t *testing.T) {
	ledger := testLedger(t)
	main := Call{SessionID: "session", Purpose: "main", Prompt: 1000,
		Segments: []cache.Segment{cache.Text("prefix", "main history", nil)}}
	leaf := main
	leaf.Purpose, leaf.Prompt, leaf.Cached = "aside:btw", 1500, 1000
	leaf.Segments = append(leaf.Segments, cache.Text("tail", "repeated question", nil))
	if got := ledger.Record(t.Context(), leaf); got != (Attribution{}) {
		t.Fatalf("first aside should have no attribution: %+v", got)
	}
	if got := ledger.Record(t.Context(), main); got.Verdict != cold {
		t.Fatalf("first main attribution = %+v", got)
	}
	for i := range MaxCalls + 2 {
		if got := ledger.Record(t.Context(), leaf); got.Verdict != hit || got.Expected == nil || *got.Expected != main.Prompt {
			t.Fatalf("aside %d attributed to the wrong call: %+v", i, got)
		}
	}
	report := ledger.Report(t.Context(), main.SessionID, main.SessionID, MaxCalls)
	if report.Summary.Calls != MaxCalls+1 || len(report.Calls) != MaxCalls || len(report.Forks) != 0 {
		t.Fatalf("unexpected cache window: summary=%+v calls=%d forks=%v", report.Summary, len(report.Calls), report.Forks)
	}
	main.Segments = append(main.Segments, cache.Text("continuation", "continue the main turn", nil))
	main.Cached = 1000
	if got := ledger.Record(t.Context(), main); got.Verdict != hit || got.Expected == nil || *got.Expected != 1000 {
		t.Fatalf("next main call lost its attribution: %+v", got)
	}
}

func TestExactToolNumbersChangePersistedAttribution(t *testing.T) {
	ledger := testLedger(t)
	call := Call{SessionID: "precision", Model: "model", Prompt: 1024, Cached: 1024}
	for i, raw := range []string{`{"const":1.00000000000000001}`, `{"const":1.00000000000000002}`, `{"const":1.00000000000000002}`} {
		segment, err := cache.Object("tools:Read", json.RawMessage(raw))
		if err != nil {
			t.Fatal(err)
		}
		call.Segments = []cache.Segment{segment}
		got := ledger.Record(t.Context(), call)
		if got.Verdict != []string{cold, prefixBroken, hit}[i] || (got.Expected != nil) != (i == 2) {
			t.Fatalf("call %d: %+v", i, got)
		}
	}
	report := ledger.Report(t.Context(), call.SessionID, call.SessionID, MaxCalls)
	if len(report.Forks) != 1 || report.Forks[0].Blame != "tools" || report.Forks[0].Label != "tools:Read" || report.Summary.ExpectedTokens != "1024" {
		t.Fatalf("report=%+v", report)
	}
}

func TestLargePrefixToleranceAndLoss(t *testing.T) {
	const prompt int64 = 9_007_199_254_741_001
	ref := &record{CallRow: CallRow{Prompt: prompt}, Segments: 2}
	if verdict, _ := decide(ref, false, prompt-180_143_985_094_821, true, time.Now()); verdict != granular {
		t.Fatalf("2%% tolerance rounded down: %s", verdict)
	}
	segments := []cache.Segment{{Chars: 1}, {Chars: 1}}
	if got := estimateLostTokens(t.Context(), segments, 1, ref); got != 4_503_599_627_370_500 {
		t.Errorf("lost=%d", got)
	}
	ref.Prompt += 2
	if got := estimateLostTokens(t.Context(), segments, 1, ref); got != 4_503_599_627_370_502 {
		t.Errorf("lost=%d", got)
	}
}
