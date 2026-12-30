package session

import (
	"bytes"
	"compress/gzip"
	"encoding/json"
	"errors"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type scanFaultControl struct {
	mu     sync.Mutex
	scans  int
	failAt int
	err    error
}

func (c *scanFaultControl) setFailAt(n int) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.failAt = n
}

func (c *scanFaultControl) count() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.scans
}

type scanFaultBackend struct {
	Backend
	control *scanFaultControl
}

func (b *scanFaultBackend) OpenLog(id string) (storage.MessageLog, error) {
	log, err := b.Backend.OpenLog(id)
	if err != nil {
		return nil, err
	}
	return &scanFaultLog{MessageLog: log, control: b.control}, nil
}

type scanFaultLog struct {
	storage.MessageLog
	control *scanFaultControl
}

func (l *scanFaultLog) Scan(yield func(json.RawMessage) bool) error {
	l.control.mu.Lock()
	l.control.scans++
	n := l.control.scans
	fail := l.control.failAt > 0 && n == l.control.failAt
	failure := l.control.err
	l.control.mu.Unlock()
	if fail {
		return failure
	}
	return l.MessageLog.Scan(yield)
}

func TestLoadPendingWaitingCandidateSkipsHistoryScan(t *testing.T) {
	ctx := testContext(t)
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	const id = "waiting-pending"
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	pending := conversation.PendingCompact{StartUUID: "u", EndUUID: "u", CompactContent: "[Compact] waiting", Timestamp: "2026-01-01T12:00:00"}
	raw, err := conversation.EncodePendingCompact(pending)
	if err != nil {
		t.Fatal(err)
	}
	if err := log.WriteAux(conversation.PendingCompactKey, raw); err != nil {
		t.Fatal(err)
	}
	control := &scanFaultControl{}
	wrapped := &scanFaultLog{MessageLog: log, control: control}
	service := NewService(ctx, Options{})
	waiting := conversation.Node{Message: &conversation.Message{Role: conversation.RoleUser, UUID: "u", Content: ptr("waiting")}}
	st := state{
		chain:   conversation.NewChain([]conversation.Node{waiting}),
		managed: &managedSession{service: service, log: wrapped, id: id},
	}
	plan, err := service.preparePending(id, wrapped, st.chain)
	if err != nil {
		t.Fatal(err)
	}
	st.applyPendingPlan(plan)
	if control.count() != 0 {
		t.Fatalf("waiting pending candidate scanned history %d times", control.count())
	}
	if st.pendingCompact == nil || st.pendingCompact.NodeID() != pending.NodeID() {
		t.Fatalf("waiting pending candidate not retained: %+v", st.pendingCompact)
	}
	if aux, err := log.ReadAux(conversation.PendingCompactKey); err != nil || len(aux) == 0 {
		t.Fatalf("waiting candidate aux was removed: %s, %v", aux, err)
	}
}

func TestLoadPendingScanFailurePreservesCandidateAndRetries(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	const id = "pending-scan-failure"
	pending := conversation.PendingCompact{StartUUID: "old", EndUUID: "old", CompactContent: "[Compact] old", Timestamp: "old"}
	seedHistory(t, root, id,
		`{"session_name":"pending","last_turn_end":"2026-01-01T12:00:00","last_turn_subtype":"success","last_interaction":"2026-01-01T11:00:00"}`,
		`{"role":"user","uuid":"old","content":"old"}`,
		`{"role":"event","type":"turn_result","uuid":"result","parent_uuid":"old","subtype":"success","ts":"2026-01-01T12:00:00"}`,
		`{"role":"user","uuid":"`+pending.NodeID()+`","sender":"compaction","unzip_last_uuid":"result","content":"old summary"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"`+pending.NodeID()+`","content":"new summary"}`,
		`{"role":"user","uuid":"question","parent_uuid":"summary","content":"next"}`)
	log, err := file.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	raw, err := conversation.EncodePendingCompact(pending)
	if err != nil {
		t.Fatal(err)
	}
	if err := log.WriteAux(conversation.PendingCompactKey, raw); err != nil {
		t.Fatal(err)
	}
	log.Seal()
	control := &scanFaultControl{failAt: 2, err: errors.New("injected history scan failure")}
	fault := &scanFaultBackend{Backend: file, control: control}
	service := coverageService(t, ctx, Options{File: fault})
	if _, err := service.Resume(ctx, id, Override{}); err == nil || !strings.Contains(err.Error(), "load pending compaction: injected history scan failure") {
		t.Fatalf("resume scan failure = %v", err)
	}
	if control.count() != 2 {
		t.Fatalf("resume scans = %d, want 2", control.count())
	}
	reader, err := file.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	if aux, err := reader.ReadAux(conversation.PendingCompactKey); err != nil || len(aux) == 0 {
		reader.Seal()
		t.Fatalf("failed pending scan deleted valid aux: %s, %v", aux, err)
	}
	reader.Seal()
	if _, err := service.Get(ctx, id); !errors.Is(err, ErrNotFound) {
		t.Fatalf("failed hydration published owner: %v", err)
	}
	control.setFailAt(0)
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil || len(snap.Messages) != 2 || snap.Messages[0].UUID != "summary" || snap.Messages[1].UUID != "question" {
		t.Fatalf("resume retry = %+v, %v", snap.Messages, err)
	}
	reader, err = file.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Seal()
	if aux, err := reader.ReadAux(conversation.PendingCompactKey); err != nil || len(aux) != 0 {
		t.Fatalf("applied pending candidate survived retry: %s, %v", aux, err)
	}
}

func TestActiveEventTargetSkipsDurableScan(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "active-event-target"
	seedHistory(t, root, id, `{"last_turn_end":"2026-01-01T12:00:00","last_turn_subtype":"success","last_interaction":"2026-01-01T11:00:00"}`,
		`{"role":"user","uuid":"u","content":"question"}`,
		`{"role":"event","type":"done","uuid":"event","parent_uuid":"u"}`)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(root, id, "history.jsonl")
	if err := os.Rename(path, path+".saved"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(path, 0o700); err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = os.Remove(path)
		_ = os.Rename(path+".saved", path)
	}()
	if _, err := service.Rewind(ctx, id, "event"); err == nil || !strings.Contains(err.Error(), "is not a message node") || strings.Contains(err.Error(), "not a regular file") {
		t.Fatalf("active event rewind = %v", err)
	}
	_, err := service.Fork(ctx, id, "event")
	missing, ok := errors.AsType[*conversation.BranchTargetNotFoundError](err)
	if !ok || !missing.IsEvent() || !strings.Contains(err.Error(), "is not a message node") || errors.Is(err, ErrNotFound) {
		t.Fatalf("active event fork = %v", err)
	}
}

func TestExpiredTargetScanFailureIsExplicit(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "expired-scan-failure"
	seedHistory(t, root, id, `{"last_turn_end":"2026-01-01T12:00:00","last_turn_subtype":"success","last_interaction":"2026-01-01T11:00:00"}`,
		`{"role":"user","uuid":"old","content":"old"}`,
		`{"role":"event","type":"turn_result","uuid":"result","parent_uuid":"old","subtype":"success","ts":"2026-01-01T12:00:00"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"result","content":"summary"}`)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(root, id, "history.jsonl")
	if err := os.Rename(path, path+".saved"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(path, 0o700); err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = os.Remove(path)
		_ = os.Rename(path+".saved", path)
	}()
	if _, err := service.Rewind(ctx, id, "old"); err == nil || !strings.Contains(err.Error(), "not a regular file") {
		t.Fatalf("expired rewind read failure = %v", err)
	}
	if _, err := service.Fork(ctx, id, "old"); err == nil {
		t.Fatal("expired fork scan failure was hidden")
	} else if _, missing := errors.AsType[*conversation.BranchTargetNotFoundError](err); missing || errors.Is(err, ErrInvalidInput) {
		t.Fatalf("expired fork classified read failure as target miss: %v", err)
	}
}

func TestGzipColdRestoreScansOnceWithMissingMetadata(t *testing.T) {
	ctx := testContext(t)
	for _, tc := range []struct {
		name     string
		rows     []string
		subtype  string
		messages int
	}{
		{"retained result", []string{
			`{"role":"user","uuid":"old","content":"old"}`,
			`{"role":"event","uuid":"result","parent_uuid":"old","type":"turn_result","subtype":"interrupted","ts":"2026-01-01T12:00:00"}`,
			`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"result","content":"[Compact] summary"}`,
			`{"role":"user","uuid":"active","parent_uuid":"summary","content":"next"}`,
		}, "interrupted", 2},
		{"no reachable result", []string{
			`{"role":"user","uuid":"old","content":"old"}`,
			`{"role":"user","uuid":"active","parent_uuid":"old","content":"next"}`,
		}, "", 2},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			file, err := storage.NewFile(root)
			if err != nil {
				t.Fatal(err)
			}
			const id = "gzip-scan"
			dir := filepath.Join(root, id)
			if err := os.MkdirAll(dir, 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(dir, "metadata.json"), []byte(`{}`), 0o600); err != nil {
				t.Fatal(err)
			}
			var packed strings.Builder
			zw := gzip.NewWriter(&packed)
			if _, err := zw.Write([]byte(strings.Join(tc.rows, "\n") + "\n")); err != nil {
				t.Fatal(err)
			}
			if err := zw.Close(); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(dir, "history.jsonl.gz"), []byte(packed.String()), 0o600); err != nil {
				t.Fatal(err)
			}
			control := &scanFaultControl{}
			fault := &scanFaultBackend{Backend: file, control: control}
			service := coverageService(t, ctx, Options{File: fault})
			snap, err := service.Resume(ctx, id, Override{})
			if err != nil || len(snap.Messages) != tc.messages {
				t.Fatalf("gzip resume messages=%d err=%v", len(snap.Messages), err)
			}
			if value(snap.Metadata.LastTurnSubtype) != tc.subtype {
				t.Fatalf("last turn subtype = %q, want %q", value(snap.Metadata.LastTurnSubtype), tc.subtype)
			}
			if got := control.count(); got != 1 {
				t.Fatalf("gzip cold restore scanned history %d times, want 1", got)
			}
		})
	}
}

func TestColdStaleMetadataAdvancesAcrossSummary(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "stale-summary-metadata"
	seedHistory(t, root, id,
		`{"last_turn_end":"2026-01-01T12:00:00","last_turn_subtype":"interrupted","last_interaction":"2026-01-01T13:00:00"}`,
		`{"role":"user","uuid":"u1","content":"first"}`,
		`{"role":"event","type":"turn_result","uuid":"r1","parent_uuid":"u1","subtype":"success","ts":"2026-01-02T12:00:00"}`,
		`{"role":"user","uuid":"u2","parent_uuid":"r1","content":"second"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"u2","content":"[Compact] summary"}`)
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil || len(snap.Messages) != 1 || snap.Messages[0].UUID != "summary" {
		t.Fatalf("cold window: %+v, %v", snap.Messages, err)
	}
	if value(snap.Metadata.LastTurnSubtype) != "success" || value(snap.Metadata.LastTurnEnd) != "2026-01-02T12:00:00" {
		t.Fatalf("stale metadata not reconciled across summary: %+v", snap.Metadata)
	}
}

func TestNeedsTurnResultTrustsConfirmedMetadata(t *testing.T) {
	for _, tc := range []struct {
		name string
		meta storage.Metadata
		want bool
	}{
		{"missing", storage.Metadata{}, true},
		{"missing subtype", storage.Metadata{LastTurnEnd: ptr("2026-01-01T12:00:00")}, true},
		{"invalid timestamp", storage.Metadata{LastTurnEnd: ptr("bad"), LastTurnSubtype: ptr("success")}, true},
		{"missing interaction trusted", storage.Metadata{LastTurnEnd: ptr("2026-01-01T12:00:00"), LastTurnSubtype: ptr("success")}, false},
		{"invalid interaction", storage.Metadata{
			LastTurnEnd: ptr("2026-01-01T12:00:00"), LastTurnSubtype: ptr("success"), LastInteraction: ptr("bad"),
		}, true},
		{"stale before interaction", storage.Metadata{
			LastTurnEnd: ptr("2026-01-01T12:00:00"), LastTurnSubtype: ptr("success"), LastInteraction: ptr("2026-01-01T13:00:00"),
		}, true},
		{"confirmed", storage.Metadata{
			LastTurnEnd: ptr("2026-01-01T12:00:00"), LastTurnSubtype: ptr("success"), LastInteraction: ptr("2026-01-01T11:00:00"),
		}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := needsTurnResult(&tc.meta); got != tc.want {
				t.Fatalf("needsTurnResult = %v, want %v", got, tc.want)
			}
		})
	}
	if needsTurnResult(nil) {
		t.Fatal("nil metadata requested a retained lookup")
	}
}

func TestColdRestoreLogsSkippedWindowRecord(t *testing.T) {
	ctx := testContext(t)
	var logs bytes.Buffer
	service, _, root := fileService(t, ctx, Options{Logger: slog.New(slog.NewTextHandler(&logs, &slog.HandlerOptions{Level: slog.LevelDebug}))})
	const id = "restore-debug-log"
	seedHistory(t, root, id,
		`{"last_turn_end":"2026-01-01T12:00:00","last_turn_subtype":"success","last_interaction":"2026-01-01T11:00:00"}`,
		`{"role":"user","uuid":"u","content":"question"}`,
		`{"role":"assistant","uuid":"bad","parent_uuid":"u","content":"derived"}`,
		`{"role":"user","uuid":"tail","parent_uuid":"bad","content":"next"}`)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(logs.String(), "Skipping unreadable session history record") || !strings.Contains(logs.String(), "derived field") {
		t.Fatalf("restore skip not logged: %s", logs.String())
	}
}

func TestColdBranchTargetClassification(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "cold-target-classification"
	seedHistory(t, root, id,
		`{"last_turn_end":"2026-01-01T12:00:00","last_turn_subtype":"success","last_interaction":"2026-01-01T11:00:00"}`,
		`{"role":"user","uuid":"old","content":"old"}`,
		`{"role":"event","type":"turn_result","uuid":"result","parent_uuid":"old","subtype":"success","ts":"2026-01-01T12:00:00"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"result","content":"summary"}`,
		`{"role":"user","uuid":"question","parent_uuid":"summary","content":"next"}`)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	for _, call := range []struct {
		name string
		run  func() error
	}{
		{"fork old", func() error { _, err := service.Fork(ctx, id, "old"); return err }},
		{"rewind old", func() error { _, err := service.Rewind(ctx, id, "old"); return err }},
	} {
		err := call.run()
		if !errors.Is(err, ErrInvalidInput) || !strings.Contains(err.Error(), "outside the active window") {
			t.Fatalf("%s = %v", call.name, err)
		}
	}
	for _, target := range []string{"result", "unknown"} {
		_, err := service.Fork(ctx, id, target)
		missing, ok := errors.AsType[*conversation.BranchTargetNotFoundError](err)
		if !ok || errors.Is(err, ErrNotFound) {
			t.Fatalf("fork %q = %v", target, err)
		}
		if target == "result" && (!missing.IsEvent() || !strings.Contains(err.Error(), "is not a message node")) {
			t.Fatalf("fork expired event = %v", err)
		}
		if target == "unknown" && (missing.IsEvent() || !strings.Contains(err.Error(), "not found in history")) {
			t.Fatalf("fork missing target = %v", err)
		}
		if _, err := service.Rewind(ctx, id, target); err == nil ||
			(target == "result" && !strings.Contains(err.Error(), "is not a message node")) ||
			(target == "unknown" && !strings.Contains(err.Error(), "not found in history")) {
			t.Fatalf("rewind %q = %v", target, err)
		}
	}
}

func TestInstallHistoryReleasesReplacedBodies(t *testing.T) {
	big := strings.Repeat("x", 1<<20)
	small := "root"
	cases := []struct {
		name  string
		build func(t *testing.T, chain *conversation.Chain) conversation.HistoryPlan
	}{
		{"manual", func(t *testing.T, chain *conversation.Chain) conversation.HistoryPlan {
			plan, err := chain.PlanManualCommit(chain.PlanManualCompact(), "[Compact] short", "manual-summary", "2026-01-01T12:00:00")
			if err != nil {
				t.Fatal(err)
			}
			return plan
		}},
		{"pending", func(t *testing.T, chain *conversation.Chain) conversation.HistoryPlan {
			pending := conversation.PendingCompact{
				StartUUID: "root", EndUUID: "body", CompactContent: "[Compact] short", Timestamp: "2026-01-01T12:00:00",
			}
			plan, err := chain.PlanPendingCompact(pending, nil, func() string { return "pending-tail" }, "2026-01-01T12:00:00")
			if err != nil {
				t.Fatal(err)
			}
			return plan
		}},
		{"rewind", func(t *testing.T, chain *conversation.Chain) conversation.HistoryPlan {
			plan, err := chain.PlanRewind("body", "rewound", "2026-01-01T12:00:00")
			if err != nil {
				t.Fatal(err)
			}
			return plan.HistoryPlan
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			chain := conversation.NewChain([]conversation.Node{
				{Message: &conversation.Message{UUID: "root", Role: conversation.RoleUser, Content: &small}},
				{Message: &conversation.Message{UUID: "body", ParentUUID: "root", Role: conversation.RoleUser, Content: &big}},
			})
			st := state{chain: chain}
			plan := tc.build(t, chain)
			if err := st.installHistory(plan); err != nil {
				t.Fatal(err)
			}
			if st.chain == chain {
				t.Fatal("replacement reused the old chain pointer")
			}
			if len(st.chain.Active()) != 1 || len(st.chain.Active()[0].Message.Text()) > 16 ||
				len(st.chain.Window()) != 1 || len(strings.Split(st.chain.Window()[0].Text(), "")) >= 1000 {
				t.Fatalf("replacement retained body: %+v", st.chain.Window())
			}
			if _, ok := st.chain.Find("body"); ok {
				t.Fatal("replacement kept old body UUID indexed")
			}
		})
	}
}
