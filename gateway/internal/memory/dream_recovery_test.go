package memory

import (
	"context"
	"log/slog"
	"slices"
	"testing"
	"time"
)

func TestDreamCancellationDuringSaveReportsUncertaintyAndSkipsRemainingNotes(t *testing.T) {
	s := newTestStore(t)
	memoryPage(t, s, Browse{})
	db := s.pools.Load().writer
	db.SetMaxOpenConns(1)
	held, err := db.Conn(t.Context())
	must(t, held, err)
	defer held.Close()
	waits := db.Stats().WaitCount
	notes := map[string]int64{}
	dreamer := NewDreamer(s, slog.Default(), func(outcome string, count int64) { notes[outcome] += count })
	var notices []string
	batch := DreamBatch{SessionID: "one", MessageUUID: "u", Count: 6,
		Notice: func(level, message string) { notices = append(notices, level+" "+message) },
		Generate: func(context.Context, string) (DreamReply, error) {
			return DreamReply{Content: `[{"summary":"first","content":"evidence"},{"summary":"second","content":"evidence"}]`, Model: "model", StopReason: new("stop")}, nil
		},
	}
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	done := make(chan string, 1)
	go func() { done <- dreamer.Run(ctx, batch) }()
	// Wait until the first write has entered database/sql, before allowing any commit.
	tick := time.NewTicker(time.Millisecond)
	defer tick.Stop()
	deadline := time.After(5 * time.Second)
	for db.Stats().WaitCount == waits {
		select {
		case <-tick.C:
		case outcome := <-done:
			t.Fatalf("first candidate never waited: %s", outcome)
		case <-deadline:
			t.Fatal("timed out waiting for the first write")
		}
	}
	cancel()
	select {
	case outcome := <-done:
		if outcome != "cancelled" || notes["unconfirmed"] != 1 || notes["skipped"] != 1 || notes["inserted"] != 0 || notes["failed"] != 0 {
			t.Fatalf("interrupted: %s %+v", outcome, notes)
		}
	case <-deadline:
		t.Fatal("cancellation did not release the waiting writer")
	}
	if !slices.Equal(notices, []string{"warning 记忆整理已保存 0 条，0 条保存失败。1 条提交结果未确认。1 条未尝试。"}) {
		t.Fatalf("notices: %v", notices)
	}
	if err := held.Close(); err != nil {
		t.Fatal(err)
	}
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 0 {
		t.Fatalf("unexpected writes: %+v", p)
	}
	if outcome := dreamer.Run(t.Context(), batch); outcome != "saved" || notes["inserted"] != 2 || len(memoryPage(t, s, Browse{}).Items) != 2 {
		t.Fatalf("retry: %s %+v", outcome, notes)
	}
}

func TestDreamPartialWriteCarriesReviewWindowUntilEmptySuccess(t *testing.T) {
	s := newTestStore(t)
	memoryPage(t, s, Browse{})
	memorySQL(t, s.pools.Load().writer, `CREATE TRIGGER fail_one BEFORE INSERT ON memory_documents
        WHEN NEW.summary='second' BEGIN SELECT RAISE(ABORT, 'injected'); END`)
	progress := DreamProgress{Confirmed: DreamMinimumCalls}
	var notices []string
	dreamer := NewDreamer(s, slog.Default(), nil)
	run := func(content string, wantCount int64) string {
		t.Helper()
		if !progress.Eligible() {
			t.Fatalf("not eligible: %+v", progress)
		}
		through, count := progress.Admit()
		if count != wantCount || progress.Eligible() {
			t.Fatalf("admit: count=%d progress=%+v", count, progress)
		}
		outcome := dreamer.Run(t.Context(), DreamBatch{SessionID: "one", MessageUUID: "u", Count: count,
			Notice: func(level, message string) { notices = append(notices, level+" "+message) },
			Generate: func(context.Context, string) (DreamReply, error) {
				return DreamReply{Content: content, Model: "model", StopReason: new("end_turn")}, nil
			},
		})
		progress.Finish(through, outcome)
		return outcome
	}
	const first = `{"summary":"first","content":"proof"}`
	const second = `{"summary":"second","content":"rejected"}`
	if got := run("["+first+","+second+"]", 6); got != "partial" {
		t.Fatalf("partial: %s", got)
	}
	progress.Confirmed += 6
	if got := run("["+second+"]", 12); got != "write_error" {
		t.Fatalf("failed: %s", got)
	}
	progress.Confirmed += 6
	if got := run("[]", 18); got != "empty" || progress.ReviewedThrough != 18 {
		t.Fatalf("empty: %s %+v", got, progress)
	}
	if !slices.Equal(notices, []string{"warning 记忆整理已保存 1 条，1 条保存失败。", "warning 记忆整理已保存 0 条，1 条保存失败。"}) {
		t.Fatalf("notices: %v", notices)
	}
	if p := memoryPage(t, s, Browse{Sources: []string{Dream}}); len(p.Items) != 1 || p.Items[0].Summary != "first" {
		t.Fatalf("partial notes: %+v", p)
	}
}

func TestDreamRequiresSourceAndDiscardsTimedOutReply(t *testing.T) {
	s := newTestStore(t)
	var notices []string
	calls := 0
	batch := DreamBatch{SessionID: "one", Count: 6,
		Generate: func(context.Context, string) (DreamReply, error) {
			calls++
			return DreamReply{Content: `[{"summary":"late","content":"evidence"}]`, Model: "model", StopReason: new("stop")}, context.DeadlineExceeded
		},
		Notice: func(level, message string) { notices = append(notices, level+" "+message) },
	}
	d := NewDreamer(s, slog.Default(), nil)
	if got := d.Run(t.Context(), batch); got != "generation_error" || calls != 0 {
		t.Fatalf("missing UUID: %s calls=%d", got, calls)
	}
	batch.MessageUUID = "u"
	if got := d.Run(t.Context(), batch); got != "generation_error" || calls != 1 {
		t.Fatalf("late reply: %s calls=%d", got, calls)
	}
	if !slices.Equal(notices, []string{"warning 记忆整理失败，未保存记录。", "warning 记忆整理生成失败（调用超时），未保存记录。"}) {
		t.Fatalf("warnings: %v", notices)
	}
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 0 {
		t.Fatalf("invalid evidence saved: %+v", p)
	}
}
