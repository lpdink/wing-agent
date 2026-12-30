package session

import (
	"bytes"
	"encoding/json"
	"errors"
	"log/slog"
	"os"
	"strings"
	"sync"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type pendingActionLog struct {
	storage.MessageLog
	data    json.RawMessage
	readErr error
	deleted bool
}

func (l *pendingActionLog) ReadAux(string) (json.RawMessage, error) { return l.data, l.readErr }
func (l *pendingActionLog) DeleteAux(string) error {
	l.deleted = true
	return nil
}

func TestPreparePendingClearBranches(t *testing.T) {
	ctx := testContext(t)
	service := NewService(ctx, Options{})
	active := conversation.NewChain(nil)
	for _, tc := range []struct {
		name        string
		log         *pendingActionLog
		chain       *conversation.Chain
		failureKind string
	}{
		{
			name:        "aux read failure",
			log:         &pendingActionLog{readErr: os.ErrPermission},
			failureKind: compactStorageKind(os.ErrPermission),
		},
		{
			name:        "invalid pending payload",
			log:         &pendingActionLog{data: json.RawMessage(`{broken`)},
			failureKind: "invalid_pending",
		},
		{
			name: "already active pending node",
			log: func() *pendingActionLog {
				pending := conversation.PendingCompact{StartUUID: "u", EndUUID: "u", CompactContent: "[Compact] done", Timestamp: "2026-01-01T12:00:00"}
				raw, err := conversation.EncodePendingCompact(pending)
				if err != nil {
					t.Fatal(err)
				}
				return &pendingActionLog{data: raw}
			}(),
			chain: func() *conversation.Chain {
				pending := conversation.PendingCompact{StartUUID: "u", EndUUID: "u", CompactContent: "[Compact] done", Timestamp: "2026-01-01T12:00:00"}
				return conversation.NewChain([]conversation.Node{{Message: &conversation.Message{UUID: pending.NodeID(), Role: conversation.RoleUser}}})
			}(),
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			chain := tc.chain
			if chain == nil {
				chain = active
			}
			plan, err := service.preparePending("pending-clear", tc.log, chain)
			if err != nil {
				t.Fatal(err)
			}
			if plan.action != pendingClear || plan.failureKind != tc.failureKind {
				t.Fatalf("plan = %+v, want clear failure=%q", plan, tc.failureKind)
			}
			st := state{managed: &managedSession{service: service, log: tc.log, id: "pending-clear"}, chain: chain}
			st.applyPendingPlan(plan)
			if !tc.log.deleted || st.pendingCompact != nil {
				t.Fatalf("pending aux not cleared: deleted=%v pending=%+v", tc.log.deleted, st.pendingCompact)
			}
		})
	}
}

func TestInstallHistoryRejectsInvalidPlan(t *testing.T) {
	base := conversation.NewChain(nil)
	plan, err := base.PlanAppend([]conversation.Node{{Message: &conversation.Message{UUID: "v", Role: conversation.RoleUser}}}, messageID, "now")
	if err != nil {
		t.Fatal(err)
	}
	st := state{chain: conversation.NewChain([]conversation.Node{{Message: &conversation.Message{UUID: "u", Role: conversation.RoleUser}}})}
	if err := st.installHistory(plan); err == nil {
		t.Fatal("base tip mismatch installed")
	}
	if st.chain.Tip() != "u" {
		t.Fatalf("failed install changed chain tip to %q", st.chain.Tip())
	}
}

func TestResolveAbsentBranchTargetWithoutManagedLog(t *testing.T) {
	st := state{}
	missing := conversation.NewBranchTargetNotFound("missing", false)
	if got, scanErr := st.resolveAbsentBranchTarget("missing", missing); scanErr != nil || got != missing {
		t.Fatalf("nil managed resolution = %v, %v", got, scanErr)
	}
	event := conversation.NewBranchTargetNotFound("event", true)
	if got, scanErr := st.resolveAbsentBranchTarget("event", event); scanErr != nil || got != event {
		t.Fatalf("event resolution = %v, %v", got, scanErr)
	}
	other := errors.New("other error")
	if got, scanErr := st.resolveAbsentBranchTarget("x", other); scanErr != nil || got != other {
		t.Fatalf("non-target resolution = %v, %v", got, scanErr)
	}
}

func TestColdCorruptHistoryProjectionDeclines(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "corrupt-history"
	seedHistory(t, root, id,
		`{"last_turn_end":"2026-01-01T12:00:00","last_turn_subtype":"success","last_interaction":"2026-01-01T11:00:00"}`,
		`{"role":"assistant","uuid":"bad","content":"derived"}`)
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil || len(snap.Messages) != 0 {
		t.Fatalf("corrupt history resume = %+v, %v", snap.Messages, err)
	}
}

type saveMetadataErrorBackend struct {
	Backend
	err error
}

func (b *saveMetadataErrorBackend) SaveMetadata(string, storage.Metadata) error { return b.err }

func TestColdMetadataSaveFailureWarnsAndPublishes(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	const id = "metadata-save-warning"
	seedHistory(t, root, id,
		`{"last_turn_end":"2026-01-01T12:00:00","last_turn_subtype":"interrupted","last_interaction":"2026-01-01T13:00:00"}`,
		`{"role":"user","uuid":"u1","content":"first"}`,
		`{"role":"event","type":"turn_result","uuid":"r1","parent_uuid":"u1","subtype":"success","ts":"2026-01-02T12:00:00"}`)
	var logs bytes.Buffer
	service := coverageService(t, ctx, Options{
		File:   &saveMetadataErrorBackend{Backend: file, err: os.ErrPermission},
		Logger: slog.New(slog.NewTextHandler(&logs, nil)),
	})
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	if value(snap.Metadata.LastTurnSubtype) != "success" || value(snap.Metadata.LastTurnEnd) != "2026-01-02T12:00:00" {
		t.Fatalf("metadata not reconciled in memory: %+v", snap.Metadata)
	}
	if !strings.Contains(logs.String(), "Could not align persisted session metadata") {
		t.Fatalf("metadata save warning missing: %s", logs.String())
	}
}

func TestNewWithHistoryStartsOwner(t *testing.T) {
	ctx := testContext(t)
	content := "hello"
	owner := New(ctx, "direct-history", nil, []conversation.Message{
		{UUID: "u", Role: conversation.RoleUser, Content: &content},
	}, nil)
	defer owner.Close(ctx)
	snap, err := owner.Snapshot(ctx)
	if err != nil || len(snap.Messages) != 1 || snap.Messages[0].UUID != "u" {
		t.Fatalf("snapshot = %+v, %v", snap.Messages, err)
	}
}

type blockingScanBackend struct {
	Backend
	blockAt int
	entered chan struct{}
	release chan struct{}
}

type blockingScanLog struct {
	storage.MessageLog
	mu      sync.Mutex
	count   int
	blockAt int
	entered chan struct{}
	release chan struct{}
}

func (l *blockingScanLog) Scan(yield func(json.RawMessage) bool) error {
	l.mu.Lock()
	l.count++
	n := l.count
	l.mu.Unlock()
	if n == l.blockAt {
		close(l.entered)
		<-l.release
	}
	return l.MessageLog.Scan(yield)
}

func (b *blockingScanBackend) OpenLog(id string) (storage.MessageLog, error) {
	log, err := b.Backend.OpenLog(id)
	if err != nil {
		return nil, err
	}
	return &blockingScanLog{MessageLog: log, blockAt: b.blockAt, entered: b.entered, release: b.release}, nil
}

func TestPendingScanRunsOutsideServiceLock(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	const id = "pending-scan-lock"
	seedHistory(t, root, id,
		`{"last_turn_end":"2026-01-01T12:00:00","last_turn_subtype":"interrupted","last_interaction":"2026-01-01T11:00:00"}`,
		`{"role":"user","uuid":"u1","content":"old"}`,
		`{"role":"event","type":"turn_result","uuid":"r1","parent_uuid":"u1","subtype":"interrupted","ts":"2026-01-01T12:00:00"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"r1","content":"[Compact] summary"}`,
		`{"role":"user","uuid":"question","parent_uuid":"summary","content":"next"}`)
	log, err := file.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	pending := conversation.PendingCompact{StartUUID: "old", EndUUID: "old", CompactContent: "[Compact] stale", Timestamp: "2026-01-01T12:00:00"}
	raw, err := conversation.EncodePendingCompact(pending)
	if err != nil {
		t.Fatal(err)
	}
	if err := log.WriteAux(conversation.PendingCompactKey, raw); err != nil {
		t.Fatal(err)
	}
	log.Seal()
	entered, release := make(chan struct{}), make(chan struct{})
	backend := &blockingScanBackend{Backend: file, blockAt: 2, entered: entered, release: release}
	service := coverageService(t, ctx, Options{File: backend})
	resumed := make(chan error, 1)
	go func() {
		_, err := service.Resume(ctx, id, Override{})
		resumed <- err
	}()
	select {
	case <-entered:
	case <-ctx.Done():
		close(release)
		t.Fatal("pending validation did not reach durable scan")
	}
	queried := make(chan struct{})
	go func() {
		_ = service.owner("unrelated")
		close(queried)
	}()
	select {
	case <-queried:
	case <-ctx.Done():
		close(release)
		t.Fatal("service query blocked during pending scan")
	}
	close(release)
	if err := <-resumed; err != nil {
		t.Fatal(err)
	}
	if service.owner(id) == nil {
		t.Fatal("pending scan did not publish owner")
	}
}
