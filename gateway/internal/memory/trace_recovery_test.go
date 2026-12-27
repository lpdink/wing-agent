package memory

import (
	"bytes"
	"compress/gzip"
	"encoding/json"
	"errors"
	"log/slog"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func replaceHistory(t *testing.T, root, id, text string) {
	t.Helper()
	dir := filepath.Join(root, id)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "history.jsonl")
	if err := os.WriteFile(path+".tmp", []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(path+".tmp", path); err != nil {
		t.Fatal(err)
	}
}

func traceIndex(t *testing.T, s *Store, root string, coverage func(string, float64)) *Indexer {
	t.Helper()
	files, err := storage.NewFile(root)
	must(t, files, err)
	idx, err := NewIndexer(s, root, files.OpenHistoryForTrace, slog.Default(), coverage)
	return must(t, idx, err)
}

func closeTraceIndex(t *testing.T, idx *Indexer) {
	t.Helper()
	if err := idx.Close(); err != nil {
		t.Fatal(err)
	}
}

func advanceTrace(t *testing.T, idx *Indexer, steps int) {
	t.Helper()
	for range steps {
		if err := idx.Step(t.Context()); err != nil {
			t.Fatal(err)
		}
	}
}

func TestPendingSegmentsSurviveRestartAndVerifyTheUnsavedTail(t *testing.T) {
	root, s := t.TempDir(), newTestStore(t)
	// A line per segment forces a checkpoint before the entire message is saved.
	body := strings.Repeat("--checkpoint "+strings.Repeat(" ", 7900)+"\n", 33) + strings.Repeat(" ", 512) + "--protected-tail"
	raw, err := json.Marshal(map[string]string{"role": "user", "uuid": "message", "content": body})
	original := string(must(t, raw, err)) + "\n"
	replaceHistory(t, root, "source", original)
	query := Browse{Sources: []string{Trace}, MessageUUID: new("message"), Limit: new(int64(100))}
	published := func() map[int64]int64 {
		idx := traceIndex(t, s, root, nil)
		defer closeTraceIndex(t, idx)
		advanceTrace(t, idx, 1)
		first := memoryPage(t, s, query)
		if len(first.Items) == 0 || len(first.Items) >= 34 || !slices.Contains(first.Warnings, LaggingWarning) {
			t.Fatalf("partial page: %d %v", len(first.Items), first.Warnings)
		}
		ids := make(map[int64]int64, len(first.Items))
		for _, h := range first.Items {
			d, err := s.Get(t.Context(), h.ID)
			if err != nil || d.Segment == nil || ids[*d.Segment] != 0 {
				t.Fatalf("initial segment for ID %d: %+v %v", h.ID, d, err)
			}
			ids[*d.Segment] = h.ID
		}
		return ids
	}()
	if err := s.Close(); err != nil {
		t.Fatal(err)
	}
	cold := New(s.path, nil)
	defer cold.Close()
	next := traceIndex(t, cold, root, nil)
	defer next.Close()
	replaceHistory(t, root, "source", strings.Replace(original, "--protected-tail", "--different-tail", 1))
	advanceTrace(t, next, 1)
	if p := memoryPage(t, cold, query); len(p.Items) != 0 || !slices.Contains(p.Warnings, pausedWarning) {
		t.Fatalf("pending prefix not protected: %d %v", len(p.Items), p.Warnings)
	}
	replaceHistory(t, root, "source", original)
	advanceTrace(t, next, 2)
	page := memoryPage(t, cold, query)
	if len(page.Items) != 34 || len(page.Warnings) != 0 {
		t.Fatalf("replay: %d %v", len(page.Items), page.Warnings)
	}
	segments := make([]string, len(page.Items))
	for _, h := range page.Items {
		d, err := cold.Get(t.Context(), h.ID)
		if err != nil || d.Segment == nil || *d.Segment < 1 || *d.Segment > 34 {
			t.Fatalf("detail: %+v %v", d, err)
		}
		if id, ok := published[*d.Segment]; ok {
			if h.ID != id {
				t.Fatalf("segment %d changed ID from %d to %d", *d.Segment, id, h.ID)
			}
			delete(published, *d.Segment)
		}
		_, segments[*d.Segment-1], _ = strings.Cut(d.Content, "\n")
	}
	if strings.Join(segments, "") != body {
		t.Fatal("replayed segments lost or duplicated content")
	}
	if len(published) != 0 {
		t.Fatalf("published segments missing after replay: %v", published)
	}
}

func TestTraceSaveFailureMissingSourceAndRecovery(t *testing.T) {
	root, s := t.TempDir(), newTestStore(t)
	idx := traceIndex(t, s, root, nil)
	defer idx.Close()
	const prior = `{"role":"user","uuid":"same","content":"--prior"}` + "\n"
	replaceHistory(t, root, "one", prior)
	replaceHistory(t, root, "other", prior)
	memoryPage(t, s, Browse{})
	db := s.pools.Load().writer
	memorySQL(t, db, `CREATE TRIGGER block_cursor BEFORE INSERT ON trace_cursors
        WHEN NEW.session_id='one' BEGIN SELECT RAISE(ABORT,'injected'); END`)
	search := func() Page { return memoryPage(t, s, Browse{Text: new("--prior")}) }
	advanceTrace(t, idx, 2)
	p := search()
	if len(p.Items) != 1 || !sameOptional(p.Items[0].SessionID, new("other")) || !strings.Contains(strings.Join(p.Warnings, ""), "将重试") {
		t.Fatalf("cursor failure leaked document or hid healthy source: %+v", p)
	}
	healthy := p.Items[0].ID
	memorySQL(t, db, `DROP TRIGGER block_cursor`)
	advanceTrace(t, idx, 1)
	both := search()
	if len(both.Items) != 2 || len(both.Warnings) != 0 {
		t.Fatalf("cursor retry: %+v", both)
	}
	if err := os.Remove(filepath.Join(root, "one", "history.jsonl")); err != nil {
		t.Fatal(err)
	}
	advanceTrace(t, idx, 1)
	if p := search(); len(p.Items) != 2 || !strings.Contains(strings.Join(p.Warnings, ""), "将重试") {
		t.Fatalf("transient move: %+v", p)
	}
	advanceTrace(t, idx, 2)
	if p := search(); len(p.Items) != 1 || p.Items[0].ID != healthy || !slices.Contains(p.Warnings, pausedWarning) {
		t.Fatalf("missing source: %+v", p)
	}
	replaceHistory(t, root, "one", prior)
	advanceTrace(t, idx, 1)
	if p := search(); len(p.Items) != 2 || len(p.Warnings) != 0 || p.Items[0].ID != both.Items[0].ID || p.Items[1].ID != both.Items[1].ID {
		t.Fatalf("restored: %+v", p)
	}
}

func TestLiveToolGroupWaitsForCompleteResultsAndKeepsAttribution(t *testing.T) {
	root, s := t.TempDir(), newTestStore(t)
	ratios := map[string]float64{}
	idx := traceIndex(t, s, root, func(field string, ratio float64) { ratios[field] = ratio })
	defer idx.Close()
	const prefix = `{"role":"user","uuid":"u","content":"prior","ts":"unknown"}
{"role":"assistant","uuid":"a","usage":{"model":"actual"},"workspace":"/src","content_blocks":[{"type":"text","text":"conclusion"},{"type":"tool_use","id":"g","name":"Grep","input":{"pattern":"symbol","path":"src"}},{"type":"tool_use","id":"r","name":"Read","input":{"path":"src/parser.go"}}]}
{"role":"tool","uuid":"g1","tool_call_id":"g","tool_success":true,"content":"parser.go"}

`
	replaceHistory(t, root, "live", prefix)
	advanceTrace(t, idx, 2)
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 1 || !slices.Contains(p.Warnings, LaggingWarning) {
		t.Fatalf("unfinished group: %+v", p)
	}
	result := `{"role":"tool","uuid":"r1","tool_call_id":"r","content":"` + strings.Repeat("前文 ", 100) + "--matched-token " + strings.Repeat("end ", 100) + `"}`
	replaceHistory(t, root, "live", prefix+result)
	advanceTrace(t, idx, 2)
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 1 || !slices.Contains(p.Warnings, LaggingWarning) {
		t.Fatalf("unterminated result: %+v", p)
	}
	replaceHistory(t, root, "live", prefix+result+"\n")
	advanceTrace(t, idx, 1)
	page := memoryPage(t, s, Browse{ModelName: new("actual"), Workspace: new("/src")})
	if len(page.Items) != 3 || len(page.Warnings) != 0 || ratios["workspace"] != 0.75 || ratios["model_name"] != 1 {
		t.Fatalf("attribution: %+v %v", page, ratios)
	}
	for _, text := range []string{"--matched-token", "matched token"} {
		p := memoryPage(t, s, Browse{Text: &text})
		if len(p.Items) != 1 || !sameOptional(p.Items[0].MessageUUID, new("r1")) {
			t.Fatalf("result: %+v", p)
		}
		hit := p.Items[0]
		if !strings.HasPrefix(hit.Summary, "Read · 未知 · …") || !strings.Contains(hit.Summary, "--matched-token") ||
			!strings.HasSuffix(hit.Summary, "…") || utf8.RuneCountInString(hit.Summary) > SummaryLimit {
			t.Fatalf("excerpt: %s", hit.Summary)
		}
		if err := s.Delete(t.Context(), hit.ID); !errors.Is(err, errReadOnly) {
			t.Fatalf("trace deletion: %v", err)
		}
	}
	s.SetHistoryIndex(false)
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 4 || !slices.Contains(p.Warnings, traceDisabled) {
		t.Fatalf("disabled snapshot: %+v", p)
	}
}

func TestDamagedArchiveDoesNotAttributeUnpairedResults(t *testing.T) {
	root, s := t.TempDir(), newTestStore(t)
	idx := traceIndex(t, s, root, nil)
	defer idx.Close()
	const history = `{"role":"user","uuid":"forward","sender":"agent","content":"--hidden"}
{"role":"user","uuid":"copy","usage_boundary_uuid":"copy","content":"--hidden"}
{"role":"user","content":"--hidden"}
{"role":"assistant","uuid":"a","content_blocks":[{"type":"text","text":"--kept"},{"type":"tool_use","id":"dup","name":"Bash","input":{}},{"type":"tool_use","id":"dup","name":"Read","input":{}},{"type":"tool_use","id":"twice","name":"Read","input":{}},{"type":"tool_use","id":"bad","name":"Read","input":{}}]}
{"role":"tool","uuid":"orphan","tool_call_id":"dup","content":"--hidden"}
{"role":"tool","uuid":"first","tool_call_id":"twice","content":"--hidden"}
{"role":"tool","uuid":"again","tool_call_id":"twice","content":"--hidden"}
{"role":"tool","uuid":"invalid","tool_call_id":"bad","content":{}}
`
	archived := filepath.Join(root, ".archive")
	replaceHistory(t, archived, "source", history+`{"role":`)
	advanceTrace(t, idx, 2)
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 0 || !strings.Contains(strings.Join(p.Warnings, ""), "末条记录损坏") {
		t.Fatalf("damaged group: %+v", p)
	}
	replaceHistory(t, archived, "source", history+`{"role":"user","uuid":"last","content":"--last"}`)
	advanceTrace(t, idx, 1)
	p := memoryPage(t, s, Browse{})
	if len(p.Items) != 2 || !slices.Contains(p.Warnings, "轨迹索引已跳过 2 条异常记录和 6 条未配对工具记录") {
		t.Fatalf("diagnostics: %+v", p)
	}
	if hits := memoryPage(t, s, Browse{Text: new("--hidden")}).Items; len(hits) != 0 {
		t.Fatalf("misattributed evidence: %+v", hits)
	}
	if hits := memoryPage(t, s, Browse{Text: new("--kept")}).Items; len(hits) != 1 || !sameOptional(hits[0].MessageUUID, new("a")) {
		t.Fatalf("lost assistant: %+v", hits)
	}
}

func TestTraceStorageFailureAndDiscoveryFaultAreRetryable(t *testing.T) {
	root, s := t.TempDir(), newTestStore(t)
	idx := traceIndex(t, s, root, nil)
	defer idx.Close()
	replaceHistory(t, root, "source", `{"role":"user","uuid":"u","content":"--retained"}`+"\n")
	if err := os.MkdirAll(s.path, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := idx.Step(t.Context()); !errors.Is(err, errUnavailable) {
		t.Fatalf("storage fault: %v", err)
	}
	if err := os.Remove(s.path); err != nil {
		t.Fatal(err)
	}
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 0 || !strings.Contains(strings.Join(p.Warnings, ""), "暂时无法扫描") {
		t.Fatalf("silent storage failure: %+v", p)
	}
	archive := filepath.Join(root, ".archive")
	if err := os.WriteFile(archive, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	if err := idx.Step(t.Context()); err == nil {
		t.Fatal("archive discovery fault was not reported")
	}
	p := memoryPage(t, s, Browse{})
	if len(p.Items) != 1 || !strings.Contains(strings.Join(p.Warnings, ""), "暂时无法扫描") {
		t.Fatalf("live source blocked: %+v", p)
	}
	if err := os.Remove(archive); err != nil {
		t.Fatal(err)
	}
	advanceTrace(t, idx, 2)
	if after := memoryPage(t, s, Browse{}); len(after.Warnings) != 0 || len(after.Items) != 1 || after.Items[0].ID != p.Items[0].ID {
		t.Fatalf("retry: %+v", after)
	}
}

func TestOversizedToolGroupRetriesAfterReplacement(t *testing.T) {
	root, s := t.TempDir(), newTestStore(t)
	idx := traceIndex(t, s, root, nil)
	defer idx.Close()
	const call = `{"role":"assistant","uuid":"a","content_blocks":[{"type":"tool_use","id":"r","name":"Read","input":{"path":"file"}}]}` + "\n"
	const result = `{"role":"tool","uuid":"r","tool_call_id":"r","content":"--answer"}` + "\n"
	replaceHistory(t, root, "source", call+strings.Repeat(result, 4097))
	advanceTrace(t, idx, 4097/traceReadLines+2)
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 0 || !strings.Contains(strings.Join(p.Warnings, ""), "超出读取容量") {
		t.Fatalf("oversized group: %+v", p)
	}
	replaceHistory(t, root, "source", call+result)
	advanceTrace(t, idx, 1)
	if p := memoryPage(t, s, Browse{Text: new("--answer")}); len(p.Items) != 1 || len(p.Warnings) != 0 {
		t.Fatalf("replacement: %+v", p)
	}
}

func TestOfflineResetAfterTraceConflictIsAtomic(t *testing.T) {
	ctx, root, s := t.Context(), t.TempDir(), newTestStore(t)
	const prior = `{"role":"user","uuid":"one","content":"--original"}` + "\n"
	const tentative = `{"role":"user","uuid":"two","content":"--tentative"}` + "\n"
	const conflict = `{"role":"user","uuid":"one","content":"--conflict"}` + "\n"
	originalID := func() int64 {
		idx := traceIndex(t, s, root, nil)
		defer closeTraceIndex(t, idx)
		replaceHistory(t, root, "source", prior)
		advanceTrace(t, idx, 2)
		before := memoryPage(t, s, Browse{})
		if len(before.Items) != 1 {
			t.Fatalf("prior: %+v", before)
		}
		replaceHistory(t, root, "source", prior+tentative+conflict)
		advanceTrace(t, idx, 1)
		if p := memoryPage(t, s, Browse{}); len(p.Items) != 0 || !slices.Contains(p.Warnings, pausedWarning) {
			t.Fatalf("conflict: %+v", p)
		}
		if _, err := s.Get(ctx, before.Items[0].ID); err == nil || !strings.Contains(err.Error(), pausedWarning) {
			t.Fatalf("hidden detail: %v", err)
		}
		return before.Items[0].ID
	}()
	db := s.pools.Load().writer
	stages, err := searchStages("--original")
	if err != nil {
		t.Fatal(err)
	}
	for _, target := range []string{
		"memory_documents WHEN OLD.source='trace'",
		`trace_cursors WHEN OLD.session_id='source' AND NOT EXISTS (
            SELECT 1 FROM memory_documents WHERE session_id=OLD.session_id)`,
	} {
		memorySQL(t, db, `CREATE TRIGGER reject_reset BEFORE DELETE ON `+target+`
            BEGIN SELECT RAISE(ABORT,'injected'); END`)
		if err := s.ResetTrace(ctx, root, "source"); !errors.Is(err, errUnavailable) {
			t.Fatalf("reset at %s: %v", target, err)
		}
		if p := memoryPage(t, s, Browse{}); len(p.Items) != 0 || !slices.Contains(p.Warnings, pausedWarning) {
			t.Fatalf("failed reset unpaused the source: %+v", p)
		}
		// Paused rows are hidden by the public API even if the rollback succeeded.
		var content string
		err = db.QueryRowContext(ctx, `SELECT d.content FROM memory_documents AS d
        JOIN memory_fts ON memory_fts.rowid = d.id WHERE d.id = ? AND memory_fts MATCH ?`,
			originalID, stages[0].expression).Scan(&content)
		if err != nil || content != "User\n--original" {
			t.Fatalf("reset at %s lost document or posting for ID %d: %q %v", target, originalID, content, err)
		}
		memorySQL(t, db, `DROP TRIGGER reject_reset`)
	}
	if err := s.ResetTrace(ctx, root, "source"); err != nil {
		t.Fatal(err)
	}
	replaceHistory(t, root, "source", conflict)
	rebuilt := traceIndex(t, s, root, nil)
	defer rebuilt.Close()
	advanceTrace(t, rebuilt, 2)
	p := memoryPage(t, s, Browse{})
	if len(p.Items) != 1 || len(p.Warnings) != 0 || p.Items[0].ID == originalID || !strings.Contains(p.Items[0].Summary, "--conflict") {
		t.Fatalf("rebuilt: %+v", p)
	}
	if _, err := s.Get(ctx, originalID); !errors.Is(err, errNotFound) {
		t.Fatalf("old ID: %v", err)
	}
}

func TestArchiveChecksumFailureDoesNotPublishEarlierRecords(t *testing.T) {
	root, s := t.TempDir(), newTestStore(t)
	idx := traceIndex(t, s, root, nil)
	defer idx.Close()
	dir := filepath.Join(root, ".archive", "source")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "history.jsonl.gz")
	var payload bytes.Buffer
	stream := gzip.NewWriter(&payload)
	// The first record fits in one read, the invalid trailer does not.
	content := `{"role":"user","uuid":"first","content":"--early"}` + "\n" + strings.Repeat(" ", traceReadBytes) + "\n"
	if _, err := stream.Write([]byte(content)); err != nil {
		t.Fatal(err)
	}
	if err := stream.Close(); err != nil {
		t.Fatal(err)
	}
	damaged := bytes.Clone(payload.Bytes())
	damaged[len(damaged)-8] ^= 1
	if err := os.WriteFile(path, damaged, 0o600); err != nil {
		t.Fatal(err)
	}
	advanceTrace(t, idx, 2)
	query := Browse{Text: new("--early")}
	if p := memoryPage(t, s, query); len(p.Items) != 0 || !strings.Contains(strings.Join(p.Warnings, ""), "将重试") {
		t.Fatalf("corrupt stream: %+v", p)
	}
	if err := os.WriteFile(path, payload.Bytes(), 0o600); err != nil {
		t.Fatal(err)
	}
	advanceTrace(t, idx, 3)
	if p := memoryPage(t, s, query); len(p.Items) != 1 || len(p.Warnings) != 0 {
		t.Fatalf("repaired stream: %+v", p)
	}
}
