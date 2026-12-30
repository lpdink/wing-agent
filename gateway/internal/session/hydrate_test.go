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
	pending := conversation.PendingCompact{StartUUID: "old", EndUUID: "old", Timestamp: "old"}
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
	if !reflect.DeepEqual(got.Active(), want.Active()) || got.Tip() != want.Tip() {
		t.Fatalf("full and active views disagree, tip %q", got.Tip())
	}
	if !reflect.DeepEqual(got.BranchTargets(), want.BranchTargets()) {
		t.Fatal("cold and full decoders disagree on branch targets")
	}
	if !got.DecideCompaction(nil, &pending, false, nil).DiscardPending {
		t.Fatal("cold window did not discard a pending candidate whose endpoints are outside the active window")
	}
	if _, err := got.PlanAppend([]conversation.Node{{Message: &conversation.Message{UUID: "summary", Role: conversation.RoleUser}}}, messageID, "now"); err == nil || !strings.Contains(err.Error(), "duplicate active history UUID") {
		t.Fatalf("active UUID duplicate accepted: %v", err)
	}
	// Active-only restore has no old-prefix UUID index. Uniqueness is guarded
	// against the active window only; checking the compacted prefix would
	// require a whole-history scan, which the task brief excludes.
	if _, err := got.PlanAppend([]conversation.Node{{Message: &conversation.Message{UUID: "old", Role: conversation.RoleUser}}}, messageID, "now"); err != nil {
		t.Fatalf("old-prefix UUID unexpectedly checked without a history index: %v", err)
	}
	st := state{chain: got, managed: &managedSession{service: service, log: log, id: id}}
	compareTarget := func(label string, gotErr, wantErr error) {
		t.Helper()
		if gotErr == nil || wantErr == nil {
			t.Fatalf("%s errors = %v / %v", label, gotErr, wantErr)
		}
		gotMissing, gotIsMissing := errors.AsType[*conversation.BranchTargetNotFoundError](gotErr)
		wantMissing, wantIsMissing := errors.AsType[*conversation.BranchTargetNotFoundError](wantErr)
		if gotErr.Error() != wantErr.Error() ||
			errors.Is(gotErr, conversation.ErrOutsideWindow) != errors.Is(wantErr, conversation.ErrOutsideWindow) ||
			gotIsMissing != wantIsMissing || (gotIsMissing && wantIsMissing && gotMissing.IsEvent() != wantMissing.IsEvent()) {
			t.Fatalf("%s classification = %v, full decoder = %v", label, gotErr, wantErr)
		}
	}
	for _, target := range []string{"old", "result", "unknown", pending.NodeID()} {
		if _, ok := got.Find(target); ok {
			t.Fatalf("cold window kept prefix node %q", target)
		}
		_, gotFork := got.PlanFork(nil, target, messageID)
		gotFork, scanErr := st.resolveAbsentBranchTarget(target, gotFork)
		if scanErr != nil {
			t.Fatalf("fork %q scan: %v", target, scanErr)
		}
		_, wantFork := want.PlanFork(nil, target, messageID)
		compareTarget("fork "+target, gotFork, wantFork)

		_, gotRewind := got.PlanRewind(target, "replacement", "now")
		gotRewind, scanErr = st.resolveAbsentBranchTarget(target, gotRewind)
		if scanErr != nil {
			t.Fatalf("rewind %q scan: %v", target, scanErr)
		}
		_, wantRewind := want.PlanRewind(target, "replacement", "now")
		compareTarget("rewind "+target, gotRewind, wantRewind)
	}
	current, err := got.PlanFork(log.Scan, "current", messageID)
	if err != nil || len(current.Records) != 6 || !slices.Equal(current.MediaIDs, []string{"first", "img"}) {
		t.Fatalf("full fork lost records or media: %d, %v, %v", len(current.Records), current.MediaIDs, err)
	}
	atRoot, err := got.PlanFork(log.Scan, "summary", messageID)
	if err != nil || len(atRoot.Records) != 0 || atRoot.Draft != "second" {
		t.Fatalf("summary fork revived old history: %d, %q, %v", len(atRoot.Records), atRoot.Draft, err)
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
