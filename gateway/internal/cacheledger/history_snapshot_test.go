package cacheledger

import (
	"bytes"
	"compress/zlib"
	"fmt"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
)

func TestDamagedSnapshotDisqualifiesOlderPrefixAfterRewind(t *testing.T) {
	ctx := t.Context()
	original := cache.Text("history:user", "original request", nil)
	edited := cache.Text("history:user", "edited request", nil)
	// The keys alone match the edited call. The source map and end of stream must also be trustworthy.
	keys := fmt.Sprintf(`[[%q,%q]]`, edited.Label, edited.SHA)
	for _, fault := range []struct{ name, payload string }{
		{"missing segment", `[` + keys + `,{"1":{"path":"rule","size":1,"mtime":null}}]`},
		{"invalid source", `[` + keys + `,{"0":{"path":"rule","size":"bad","mtime":null}}]`},
		{"truncated snapshot", `[` + keys + `,{}`},
		{"extra snapshot", `[` + keys + `,{}] []`},
	} {
		t.Run(fault.name, func(t *testing.T) {
			ledger := testLedger(t)
			call := Call{SessionID: "rewind", Prompt: 1100, Segments: []cache.Segment{original}}
			if first := ledger.Record(ctx, call); first.Verdict != cold {
				t.Fatalf("original = %+v", first)
			}
			call.Segments[0] = edited
			if changed := ledger.Record(ctx, call); changed.Diverged != edited.Label {
				t.Fatalf("edited = %+v", changed)
			}
			var blob bytes.Buffer
			blob.WriteByte(headVersion)
			writer := zlib.NewWriter(&blob)
			if _, err := writer.Write([]byte(fault.payload)); err != nil {
				t.Fatal(err)
			}
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
			executeSQL(t, ledger, `UPDATE cache_head SET segments=?`, blob.Bytes())
			call.Segments[0] = original
			call.Prompt = 1600
			if got := ledger.Record(ctx, call); got != (Attribution{Verdict: prefixBroken}) {
				t.Fatalf("unverified fork or credit = %+v", got)
			}
			call.Segments = append(call.Segments, cache.Text("history:next", "next", nil))
			call.Prompt, call.Cached = 2000, 600
			got := ledger.Record(ctx, call)
			if got.Verdict != underdelivery || got.Expected == nil || *got.Expected != 1600 {
				t.Fatalf("repaired reference = %+v", got)
			}
			// Only the last call incurs debt: 1000/5800 rounded to six decimal places.
			report := ledger.Report(ctx, call.SessionID, call.SessionID, MaxCalls)
			if len(report.Forks) != 1 || report.Forks[0].Blame != "composition" || report.Forks[0].Detail.Path != nil ||
				report.Summary.ExpectedTokens != "1600" || report.Summary.ProviderDebtRate == nil || *report.Summary.ProviderDebtRate != "0.172414" {
				t.Fatalf("rewind report = %+v", report)
			}
		})
	}
}

func TestFailedHistoryTrimRollsBackBothCallAndHead(t *testing.T) {
	ctx := t.Context()
	ledger := testLedger(t)
	base := cache.Text("history:user", "base", nil)
	call := Call{SessionID: "full", Prompt: 900, Segments: []cache.Segment{base}}
	// Fill the old end of the window in one statement, then record the real tip.
	executeSQL(t, ledger, `WITH RECURSIVE old(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM old WHERE n<?)
		INSERT INTO cache_call(session_id,ts,fp,purpose,model,provider,prompt,cached,verdict,segment_count)
		SELECT ?, 'old', 'old-'||n, 'main', 'm', 'p', 1, 0, 'cold', 1 FROM old`, MaxCalls-1, call.SessionID)
	ledger.Record(ctx, call)
	report := func() Report { return ledger.Report(ctx, call.SessionID, call.SessionID, MaxCalls) }
	before := report()
	if len(before.Calls) != MaxCalls || before.Calls[0].Prompt != 900 {
		t.Fatalf("window seed = %+v", before.Summary)
	}
	executeSQL(t, ledger, `CREATE TRIGGER block_trim BEFORE DELETE ON cache_call BEGIN SELECT RAISE(ABORT, 'retain'); END`)
	call.Segments[0] = cache.Text("history:user", "uncommitted", nil)
	if got := ledger.Record(ctx, call); got != (Attribution{}) || !reflect.DeepEqual(report(), before) {
		t.Fatalf("failed trim changed attribution or window: %+v", got)
	}
	executeSQL(t, ledger, `DROP TRIGGER block_trim`)
	call.Segments[0] = cache.Text("history:user", "committed", nil)
	ledger.Record(ctx, call)
	after := report()
	if len(after.Calls) != MaxCalls || after.Calls[MaxCalls-1].Fingerprint != "old-2" || len(after.Forks) != 1 ||
		after.Forks[0].Detail.SHABefore == nil || *after.Forks[0].Detail.SHABefore != base.SHA {
		t.Fatalf("wrong eviction or uncommitted head: %+v, forks=%+v", after.Summary, after.Forks)
	}
}
