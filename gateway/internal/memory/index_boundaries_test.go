package memory

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func startBoundaryIndex(t *testing.T, s *Store, root string) *Indexer {
	t.Helper()
	files, err := storage.NewFile(root)
	must(t, files, err)
	idx, err := NewIndexer(s, root, files.OpenHistoryForTrace, slog.Default(), nil)
	must(t, idx, err)
	t.Cleanup(func() {
		if err := idx.Close(); err != nil {
			t.Error(err)
		}
	})
	return idx
}

func TestTraceTruncationDuringBackfillRetriesFailedPause(t *testing.T) {
	ctx, root, s := t.Context(), t.TempDir(), newTestStore(t)
	idx := startBoundaryIndex(t, s, root)

	// Leave each reader open after the first record, with a second record in its buffer.
	const sources = traceDiscovery + 1
	anchor := `{"role":"user","uuid":"shared","content":"--anchor"}` + strings.Repeat("\n", traceReadLines)
	history := anchor + `{"role":"user","uuid":"suffix","content":"--suffix"}` + "\n"
	write := func(id, text string) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(root, id, "history.jsonl"), []byte(text), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	for i := range sources {
		id := fmt.Sprintf("source-%02d", i)
		if err := os.Mkdir(filepath.Join(root, id), 0o700); err != nil {
			t.Fatal(err)
		}
		write(id, history)
	}
	step := func() {
		t.Helper()
		if err := idx.Step(ctx); err != nil {
			t.Fatal(err)
		}
	}
	search := func(text string, id *string) Page {
		t.Helper()
		p, err := s.Browse(ctx, Browse{Text: &text, SessionID: id, Limit: new(int64(100))})
		return must(t, p, err)
	}
	step()
	first := search("--anchor", nil)
	if len(first.Items) == 0 || len(first.Items) >= sources || !slices.Contains(first.Warnings, LaggingWarning) {
		t.Fatalf("backfill not in progress: %+v", first)
	}
	victim := first.Items[0]
	write(*victim.SessionID, "")
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if err := idx.Step(cancelled); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled backfill: %v", err)
	}
	step()
	checkRetry := func() {
		t.Helper()
		p := search("--suffix", victim.SessionID)
		if len(p.Items) != 0 || !strings.Contains(strings.Join(p.Warnings, ""), "来源暂时不可用") || slices.Contains(p.Warnings, pausedWarning) {
			t.Fatalf("published stale suffix or reported uncommitted pause: %+v", p)
		}
	}
	checkRetry()
	db := s.pools.Load().writer
	if _, err := db.Exec(`CREATE TRIGGER reject_pause BEFORE INSERT ON trace_cursors
		WHEN NEW.paused=1 BEGIN SELECT RAISE(ABORT,'injected'); END`); err != nil {
		t.Fatal(err)
	}
	step()
	checkRetry()
	if _, err := db.Exec("DROP TRIGGER reject_pause"); err != nil {
		t.Fatal(err)
	}
	// Drain the other readers and cross the cursor discovery page.
	for range sources {
		step()
		if !slices.Contains(search("--suffix", nil).Warnings, LaggingWarning) {
			break
		}
	}
	others := search("--suffix", nil)
	if len(others.Items) != sources-1 || !slices.Contains(others.Warnings, pausedWarning) || slices.Contains(others.Warnings, LaggingWarning) {
		t.Fatalf("backlog blocked by truncated source: %+v", others)
	}
	if p := search("--anchor", victim.SessionID); len(p.Items) != 0 {
		t.Fatalf("paused source visible: %+v", p)
	}
	write(*victim.SessionID, history)
	// Discovery and cursor enumeration need not visit this source on the same step.
	for range 3 {
		step()
		if len(search("--anchor", victim.SessionID).Warnings) == 0 {
			break
		}
	}
	p := search("--anchor", victim.SessionID)
	if len(p.Items) != 1 || p.Items[0].ID != victim.ID || len(p.Warnings) != 0 {
		t.Fatalf("failed to preserve checkpoint on retry: %+v", p)
	}
	sessions := make(map[string]bool)
	for _, item := range search("--suffix", nil).Items {
		if sessions[*item.SessionID] {
			t.Fatalf("duplicate suffix for %s", *item.SessionID)
		}
		sessions[*item.SessionID] = true
	}
	if len(sessions) != sources {
		t.Fatalf("missing suffix: %v", sessions)
	}
}

func TestMissingCursorTableFencesMixedSearchUntilReconciled(t *testing.T) {
	ctx, root, s := t.Context(), t.TempDir(), newTestStore(t)
	note, err := s.Create(ctx, "shared", "--checkpoint", nil)
	must(t, note, err)
	idx := startBoundaryIndex(t, s, root)
	path := filepath.Join(root, "live")
	if err := os.Mkdir(path, 0o700); err != nil {
		t.Fatal(err)
	}
	const row = `{"role":"user","uuid":"one","content":"--checkpoint"}` + "\n"
	if err := os.WriteFile(filepath.Join(path, "history.jsonl"), []byte(row), 0o600); err != nil {
		t.Fatal(err)
	}
	db := s.pools.Load().writer
	var ddl string
	if err := db.QueryRow(`SELECT group_concat(sql, ';') FROM (
		SELECT sql FROM sqlite_schema WHERE tbl_name='trace_cursors' ORDER BY type DESC)`).Scan(&ddl); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec("DROP TABLE trace_cursors"); err != nil {
		t.Fatal(err)
	}
	if err := idx.Step(ctx); !errors.Is(err, errUnavailable) {
		t.Fatalf("silent reconciliation failure: %v", err)
	}
	q := Browse{Text: new("--checkpoint")}
	if p, err := s.Browse(ctx, q); !errors.Is(err, errUnavailable) || len(p.Items) != 0 {
		t.Fatalf("returned incomplete mixed results: %+v, %v", p, err)
	}
	if _, err := s.Get(ctx, note.ID); !errors.Is(err, errUnavailable) {
		t.Fatalf("unverified visibility: %v", err)
	}
	explicit := Browse{Text: q.Text, Sources: []string{Explicit}}
	if p, err := s.Browse(ctx, explicit); err != nil || len(p.Items) != 1 || p.Items[0].ID != note.ID || len(p.Warnings) != 0 {
		t.Fatalf("unaffected note: %+v, %v", p, err)
	}
	if _, err := db.Exec(ddl); err != nil {
		t.Fatal(err)
	}
	if p, err := s.Browse(ctx, q); err != nil || !strings.Contains(strings.Join(p.Warnings, ""), "暂时无法扫描历史") {
		t.Fatalf("missing reconciliation warning: %+v, %v", p, err)
	}
	if err := idx.Step(ctx); err != nil {
		t.Fatal(err)
	}
	p, err := s.Browse(ctx, q)
	if err != nil || len(p.Items) != 2 || len(p.Warnings) != 0 {
		t.Fatalf("incomplete retry: %+v, %v", p, err)
	}
	if !slices.ContainsFunc(p.Items, func(h Hit) bool { return h.ID == note.ID }) ||
		!slices.ContainsFunc(p.Items, func(h Hit) bool { return h.Source == Trace && sameOptional(h.MessageUUID, new("one")) }) {
		t.Fatalf("lost attribution: %+v", p)
	}
}

func TestArchivedToolEvidenceKeepsLocalTimeAcrossBrokenTurns(t *testing.T) {
	ctx, root, s := t.Context(), t.TempDir(), newTestStore(t)
	idx := startBoundaryIndex(t, s, root)
	archive := filepath.Join(root, ".archive", "imported")
	if err := os.MkdirAll(archive, 0o700); err != nil {
		t.Fatal(err)
	}
	// Only the last use of the same call ID has a complete, attributable result.
	const history = `{"role":"assistant","content_blocks":[{"type":"tool_use","name":"Lookup","id":"same","input":{}}]}
{"role":"tool","uuid":"invalidated","tool_call_id":"same","content":"--private"}
{broken
{"role":"tool","uuid":"orphan","tool_call_id":"same","content":"--private"}
{"role":"assistant","content_blocks":[{"type":"unknown"}]}
{"role":"assistant","content_blocks":[{"type":"text","text":"--private"}]}
{"role":"user","uuid":"untimed","ts":"unknown","content":"--reference"}
{"role":"assistant","content_blocks":[{"type":"tool_use","name":"Lookup","id":"same","input":{}}]}
{"role":"tool","uuid":"known","ts":"2026-01-14T12:30","tool_call_id":"same","content":"--reference"}
{"role":`
	if err := os.WriteFile(filepath.Join(archive, "history.jsonl"), []byte(history), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := idx.Step(ctx); err != nil {
		t.Fatal(err)
	}
	page, err := s.Browse(ctx, Browse{})
	if err != nil || len(page.Items) != 2 || !slices.Contains(page.Warnings, "轨迹索引已跳过 3 条异常记录和 2 条未配对工具记录") {
		t.Fatalf("wrong evidence after broken boundary: %+v, %v", page, err)
	}
	if p, err := s.Browse(ctx, Browse{Text: new("--private")}); err != nil || len(p.Items) != 0 {
		t.Fatalf("orphan result in index: %+v, %v", p, err)
	}
	local := time.Date(2026, 1, 14, 12, 30, 0, 0, time.Local)
	q := Browse{Text: new("--reference"), Since: new(local.UTC().Format(time.RFC3339)), Until: new(local.Add(time.Second).UTC().Format(time.RFC3339))}
	p, err := s.Browse(ctx, q)
	if err != nil || len(p.Items) != 1 || !sameOptional(p.Items[0].MessageUUID, new("known")) || !sameOptional(p.Items[0].TS, new("2026-01-14T12:30")) {
		t.Fatalf("local-time filter lost provenance: %+v, %v", p, err)
	}
}

func TestArchivedNonfiniteHistoryPreservesTraceCursor(t *testing.T) {
	ctx, root, s := t.Context(), t.TempDir(), newTestStore(t)
	idx := startBoundaryIndex(t, s, root)
	dir := filepath.Join(root, ".archive", "imported")
	if err := os.MkdirAll(dir, 0700); err != nil {
		t.Fatal(err)
	}
	const history = `{"role":"user","uuid":"before","content":"prior","extra":NaN}
{"role":"user","uuid":"after","content":"literal Infinity","extra":[-Infinity,Infinity]}`
	path := filepath.Join(dir, "history.jsonl")
	if err := os.WriteFile(path, []byte(history), 0600); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		advanceTrace(t, idx, 2)
		page, err := s.Browse(ctx, Browse{})
		if err != nil || len(page.Items) != 2 || len(page.Warnings) != 0 {
			t.Fatalf("trace read: %+v %v", page, err)
		}
		for _, uuid := range []string{"before", "after"} {
			if !slices.ContainsFunc(page.Items, func(row Hit) bool { return sameOptional(row.MessageUUID, &uuid) }) {
				t.Fatalf("missing %s in %+v", uuid, page.Items)
			}
		}
	}
	if raw, err := os.ReadFile(path); err != nil || string(raw) != history {
		t.Fatalf("source changed: %q %v", raw, err)
	}
}
