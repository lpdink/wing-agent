package session

import (
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestColdCompactHistory(t *testing.T) {
	ctx := testContext(t)
	service, store, root := fileService(t, ctx, Options{})
	const id = "cold-compact"
	pending := conversation.PendingCompact{StartUUID: "summary", EndUUID: "question", Timestamp: "old"}
	seedHistory(t, root, id, `{"yolo":false,"tools":[]}`,
		`{"role":"user","uuid":"old","media":[{"id":"first","mime":"image/png","bytes":41,"width":2,"height":3}],"content":"`+strings.Repeat("x", 2<<20)+`"}`,
		`{"role":"event","uuid":"result","parent_uuid":"old","type":"turn_result","subtype":"interrupted","ts":"2026-01-01T12:00:00"}`,
		`{"role":"user","uuid":"`+pending.NodeID()+`","sender":"compaction","unzip_last_uuid":"result","content":"first"}`,
		`{"role":"event","uuid":"other","type":"turn_result","subtype":"success","ts":"2026-01-02T12:00:00"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"`+pending.NodeID()+`","content":"second"}`,
		`{"role":"user","uuid":"question","parent_uuid":"summary","content":"next","media":[{"id":"img","mime":"image/png","bytes":123,"width":2,"height":3}]}`)
	log, meta, _, got, err := service.readSession(id, store)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	if value(meta.LastTurnSubtype) != "interrupted" || value(meta.LastTurnEnd) != "2026-01-01T12:00:00" || meta.Yolo == nil || *meta.Yolo {
		t.Fatalf("recovered metadata = %+v", meta)
	}
	var full conversation.HistoryDecoder
	if err := log.Scan(func(line json.RawMessage) bool {
		row, err := conversation.ParseRecord(line)
		if err != nil {
			t.Fatal(err)
		}
		if err := full.Append(row); err != nil {
			t.Fatal(err)
		}
		return true
	}); err != nil {
		t.Fatal(err)
	}
	want := full.Chain()
	if len(want.RetainedHistory()) != 5 || !reflect.DeepEqual(got.Active(), want.Active()) || got.Tip() != want.Tip() {
		t.Fatalf("full and active views disagree, tip %q", got.Tip())
	}
	if !reflect.DeepEqual(got.BranchTargets(), want.BranchTargets()) {
		t.Fatal("cold and full decoders disagree on branch targets")
	}
	for _, id := range []string{"old", "result", "unknown", pending.NodeID()} {
		_, fork := got.PlanFork(nil, id, nil)
		_, rewind := got.PlanRewind(id, "replacement", "now")
		_, expected := want.PlanRewind(id, "replacement", "now")
		for _, err := range []error{fork, rewind} {
			if err == nil || expected == nil || err.Error() != expected.Error() ||
				errors.Is(err, conversation.ErrOutsideWindow) != errors.Is(expected, conversation.ErrOutsideWindow) {
				t.Errorf("%q rejection = %v, want %v", id, err, expected)
			}
		}
	}
	current, err := got.PlanFork(log.Scan, "current", messageID)
	if err != nil || len(current.Records) != 6 || !slices.Equal(current.MediaIDs, []string{"first", "img"}) {
		t.Fatalf("full fork lost records or media: %d, %v, %v", len(current.Records), current.MediaIDs, err)
	}
	atRoot, err := got.PlanFork(log.Scan, "summary", messageID)
	if err != nil || len(atRoot.Records) != 0 || atRoot.Draft != "second" {
		t.Fatalf("summary fork revived old history: %d, %q, %v", len(atRoot.Records), atRoot.Draft, err)
	}
	if !got.DecideCompaction(nil, &pending, false, nil).DiscardPending {
		t.Fatal("forgot previously applied pending compact")
	}
	duplicate := conversation.Node{Message: &conversation.Message{UUID: "old", Role: conversation.RoleUser}}
	if _, err := got.PlanAppend([]conversation.Node{duplicate}, nil, "now"); err == nil {
		t.Fatal("an old UUID was accepted for append")
	}
	if old, ok := got.Find("old"); ok && old.Message != nil && old.Message.Content != nil {
		t.Fatal("cold session retained the pre-compaction message body")
	}
}

func BenchmarkColdWindow(b *testing.B) {
	for _, tc := range []struct {
		name    string
		rows    int
		compact bool
	}{
		{"small", 2, false}, {"active", 1024, false}, {"compacted", 1024, true},
	} {
		b.Run(tc.name, func(b *testing.B) {
			store, err := storage.NewFile(b.TempDir())
			if err != nil {
				b.Fatal(err)
			}
			log, err := store.OpenLog("history")
			if err != nil {
				b.Fatal(err)
			}
			defer log.Seal()
			records := []json.RawMessage{json.RawMessage(`{"role":"user","uuid":"0","content":"first"}`)}
			body := strings.Repeat("x", 4096)
			for i := 1; i <= tc.rows; i++ {
				records = append(records, fmt.Appendf(nil, `{"role":"assistant","uuid":"%d","parent_uuid":"%d","content_blocks":[{"type":"text","text":"%s"}]}`, i, i-1, body))
			}
			if tc.compact {
				records = append(records, fmt.Appendf(nil, `{"role":"user","uuid":"s","sender":"compaction","unzip_last_uuid":"%d","content":"summary"}`, tc.rows))
			}
			if result, err := log.AppendBatch(records); err != nil || result != storage.Committed {
				b.Fatal(result, err)
			}
			b.ReportAllocs()
			for b.Loop() {
				if _, _, err := loadChain(log, slog.Default(), "history"); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}
