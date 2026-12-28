package memory

import (
	"compress/gzip"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"io/fs"
	"log/slog"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
)

func must[T any](t *testing.T, value T, err error) T {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
	return value
}

func newTestStore(t *testing.T) *Store {
	t.Helper()
	store := New(filepath.Join(t.TempDir(), "memory", "memory.db"), nil)
	t.Cleanup(func() {
		if err := store.Close(); err != nil {
			t.Error(err)
		}
	})
	return store
}

func TestNotesAndConcurrentInitialization(t *testing.T) {
	s := newTestStore(t)
	var group sync.WaitGroup
	for range 12 {
		group.Go(func() {
			if _, err := s.Create(t.Context(), "Use --option-v2", "回忆可核对", nil); err != nil {
				t.Error(err)
			}
		})
	}
	group.Wait()
	first, err := s.Browse(t.Context(), Browse{Text: new("--option-v2")})
	if err != nil || len(first.Items) != 5 || first.NextOffset == nil || *first.NextOffset != 5 {
		t.Fatalf("first page: %#v %v", first, err)
	}
	last, err := s.Browse(t.Context(), Browse{Text: new("回忆"), Offset: new(int64(10))})
	if err != nil || len(last.Items) != 2 || last.NextOffset != nil {
		t.Fatalf("last page: %#v %v", last, err)
	}
	id := first.Items[0].ID
	unchanged, err := s.Update(t.Context(), id, Patch{Summary: new("Use --option-v2")})
	if err != nil || unchanged.UpdatedAt != nil {
		t.Fatalf("no-op: %#v %v", unchanged, err)
	}
	updated, err := s.Update(t.Context(), id, Patch{Summary: new("newPathName"), Content: new("last note")})
	if err != nil || updated.UpdatedAt == nil || !sameOptional(updated.TS, unchanged.TS) {
		t.Fatalf("updated: %#v %v", updated, err)
	}
	p, err := s.Browse(t.Context(), Browse{Text: new("path name")})
	if err != nil || len(p.Items) != 1 || p.Items[0].ID != id {
		t.Fatalf("edited FTS: %#v %v", p, err)
	}
	if err := s.Delete(t.Context(), id); err != nil {
		t.Fatal(err)
	}
	if _, err := s.Get(t.Context(), id); !errors.Is(err, errNotFound) {
		t.Fatalf("deleted: %v", err)
	}
	p, err = s.Browse(t.Context(), Browse{Text: new("path name")})
	if err != nil || len(p.Items) != 0 {
		t.Fatalf("stale FTS: %#v %v", p, err)
	}
	for _, suffix := range []string{"", "-wal", "-shm"} {
		info, err := os.Stat(s.path + suffix)
		if err != nil || info.Mode().Perm() != 0o600 {
			t.Errorf("database permissions %s: %v %v", suffix, info, err)
		}
	}
}

func TestIndexRecoveryAndOfflineReset(t *testing.T) {
	s := newTestStore(t)
	root := t.TempDir()
	archive := filepath.Join(root, ".archive", "one")
	if err := os.MkdirAll(archive, 0o700); err != nil {
		t.Fatal(err)
	}
	original := `{"role":"user","sender":"user","uuid":"u","content":"--original-note"}` + "\n" +
		`{"role":"assistant","uuid":"a","workspace":"/workspace","model_name":"model","content_blocks":[{"type":"text","text":"Retained conclusion"},{"type":"tool_use","id":"b","name":"Bash","input":{"command":"printf trace-marker"}},{"type":"tool_use","id":"m","name":"MemoryQuery","input":{}}]}` + "\n" +
		`{"role":"tool","uuid":"b","tool_call_id":"b","tool_success":false,"content":"--trace-marker"}` + "\n" +
		`{"role":"tool","uuid":"m","tool_call_id":"m","tool_success":true,"content":"--unindexed-recall"}`
	path := filepath.Join(archive, "history.jsonl.gz")
	write := func(text string) {
		file, err := os.Create(path + ".tmp")
		if err != nil {
			t.Fatal(err)
		}
		out := gzip.NewWriter(file)
		if _, err := out.Write([]byte(text)); err != nil {
			t.Fatal(err)
		}
		if err := errors.Join(out.Close(), file.Close(), os.Rename(path+".tmp", path)); err != nil {
			t.Fatal(err)
		}
	}
	open := func(_ context.Context, id string) (*os.File, int64, bool, error) {
		file, err := os.Open(filepath.Join(root, ".archive", id, "history.jsonl.gz"))
		if errors.Is(err, fs.ErrNotExist) {
			return nil, 0, false, nil
		}
		return file, -1, true, err
	}
	idx, err := NewIndexer(s, root, open, slog.Default(), nil)
	if err != nil {
		t.Fatal(err)
	}
	step := func() {
		if err := idx.Step(t.Context()); err != nil {
			t.Fatal(err)
		}
	}
	search := func(text string) Page {
		p, err := s.Browse(t.Context(), Browse{Text: &text, Sources: []string{Trace}})
		return must(t, p, err)
	}
	write(original)
	step()
	step()
	first := search("--original-note")
	if len(first.Items) != 1 || len(first.Warnings) != 0 {
		t.Fatalf("first query: %+v", first)
	}
	tool := search("--trace-marker")
	if len(tool.Items) != 1 || tool.Items[0].ModelName == nil || *tool.Items[0].ModelName != "model" || !strings.Contains(tool.Items[0].Summary, "Bash · 失败") {
		t.Fatalf("tool: %+v", tool)
	}
	if p := search("--unindexed-recall"); len(p.Items) != 0 {
		t.Fatalf("recall included: %+v", p)
	}
	id := first.Items[0].ID
	if _, err := s.Update(t.Context(), id, Patch{Summary: new("changed")}); !errors.Is(err, errReadOnly) {
		t.Fatalf("trace edit: %v", err)
	}
	write(strings.Replace(original, "--original-note", "--changed", 1))
	step()
	paused := search("--original-note")
	if len(paused.Items) != 0 || !slices.Contains(paused.Warnings, pausedWarning) {
		t.Fatalf("paused: %+v", paused)
	}
	if d, err := s.Get(t.Context(), id); err == nil {
		t.Fatalf("paused detail: %+v", d)
	}
	write(original)
	step()
	if p := search("--original-note"); len(p.Items) != 1 || p.Items[0].ID != id || len(p.Warnings) != 0 {
		t.Fatalf("recovered: %+v", p)
	}
	if err := idx.Close(); err != nil {
		t.Fatal(err)
	}
	if err := s.ResetTrace(t.Context(), root, "one"); err != nil {
		t.Fatal(err)
	}
	if p := search("--original-note"); len(p.Items) != 0 {
		t.Fatalf("reset: %+v", p)
	}
}

func TestPrefixResumesAcrossBudgetsAndPythonPendingCursor(t *testing.T) {
	s := newTestStore(t)
	root, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(root, "history")
	text := strings.Repeat(" ", traceReadBytes+prefixBlock+16) + "\n"
	pending := text + `{"role":"user","uuid":"u","content":"--protected-checkpoint"}` + "\n"
	prefix := newPrefix()
	prefix.add([]byte(text))
	committed := prefix.checkpoint()
	prefix.add([]byte(pending[len(text):]))
	protected := prefix.checkpoint()
	if err := os.WriteFile(path, []byte(pending), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := s.transact(t.Context(), "trace checkpoint", true, func(ctx context.Context, tx *sql.Tx) error {
		return saveCursor(ctx, tx, root, "test", traceCursor{offset: committed.offset, prefix: committed.prefix, pendingOffset: protected.offset, pendingPrefix: protected.prefix})
	}); err != nil {
		t.Fatal(err)
	}
	open := func(_ context.Context, id string) (*os.File, int64, bool, error) {
		if id != "test" {
			return nil, 0, false, nil
		}
		file, err := os.Open(path)
		return file, int64(len(pending)), false, err
	}
	idx, err := NewIndexer(s, root, open, slog.Default(), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer idx.Close()
	for range 9 {
		if err := idx.Step(t.Context()); err != nil {
			t.Fatal(err)
		}
	}
	c, err := s.traceCursor(t.Context(), root, "test")
	if err != nil || c.pendingOffset != 0 || c.offset != protected.offset || c.paused {
		t.Fatalf("cursor: %+v %v", c, err)
	}
	p, err := s.Browse(t.Context(), Browse{Text: new("--protected-checkpoint")})
	if err != nil || len(p.Items) != 1 {
		t.Fatalf("replayed: %+v %v", p, err)
	}
}

func TestDreamDoesNotWriteUnvalidatedOrCancelledCandidates(t *testing.T) {
	s := newTestStore(t)
	dreamer := NewDreamer(s, slog.Default(), nil)
	callbacks := 0
	batch := DreamBatch{SessionID: "one", Workspace: "/workspace", MessageUUID: "u", RequestID: "dream1", Count: 6,
		Notice: func(level, message string) {
			callbacks++
			if level != "warning" || !strings.Contains(message, "未保存记录") {
				t.Errorf("%s %s", level, message)
			}
		}}
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	for _, test := range []struct {
		content      string
		tool, cancel bool
		want         string
	}{
		{`[{"summary":"valid","content":"evidence"},{"summary":"a","summary":"b","content":"evidence"}]`, false, false, "invalid"},
		{`[{"summary":"valid","content":"evidence"}]`, true, false, "invalid"},
		{`[{"summary":"valid","content":"evidence"}]`, false, true, "cancelled"},
	} {
		batch.Generate = func(_ context.Context, prompt string) (DreamReply, error) {
			if !strings.Contains(prompt, "最后约 6 次助手回复") {
				t.Errorf("Dream prompt %s", prompt)
			}
			if test.cancel {
				cancel()
			}
			return DreamReply{Content: test.content, Model: "model", StopReason: new("stop"), ToolAttempted: test.tool}, nil
		}
		if got := dreamer.Run(ctx, batch); got != test.want {
			t.Errorf("Dream outcome: %s, want %s", got, test.want)
		}
	}
	if callbacks != 2 {
		t.Fatalf("notices: %d", callbacks)
	}
	p, err := s.Browse(t.Context(), Browse{})
	if err != nil || len(p.Items) != 0 {
		t.Fatalf("unexpected Dream writes: %+v %v", p, err)
	}
	batch.Notice = func(level, message string) {
		if level != "info" || !strings.Contains(message, "已保存 1 条") {
			t.Errorf("%s %s", level, message)
		}
	}
	batch.Generate = func(_ context.Context, _ string) (DreamReply, error) {
		data, _ := json.Marshal([]map[string]string{{"summary": "valid", "content": "stable evidence"}})
		return DreamReply{Content: string(data), Model: "model", StopReason: new("stop")}, nil
	}
	if got := dreamer.Run(t.Context(), batch); got != "saved" {
		t.Fatalf("Dream outcome: %s", got)
	}
	p, err = s.Browse(t.Context(), Browse{Sources: []string{Dream}})
	if err != nil || len(p.Items) != 1 || p.Items[0].MessageUUID == nil || *p.Items[0].MessageUUID != "u" {
		t.Fatalf("Dream output: %+v %v", p, err)
	}
}
