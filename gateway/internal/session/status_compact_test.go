package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"log/slog"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type pendingCompactLog struct {
	storage.MessageLog
	raw      json.RawMessage
	writeErr error
}

func (l *pendingCompactLog) DeleteAux(string) error {
	return errors.New("injected aux unlink failure")
}

func (l *pendingCompactLog) WriteAux(_ string, raw json.RawMessage) error {
	if l.writeErr == nil {
		l.raw = raw
	}
	return l.writeErr
}

func (l *pendingCompactLog) ReadAux(string) (json.RawMessage, error) { return l.raw, nil }

func TestDiscardedCompactionCannotReturnAfterReload(t *testing.T) {
	service := NewService(t.Context(), Options{})
	pending := &conversation.PendingCompact{StartUUID: "u", EndUUID: "a"}
	log := &pendingCompactLog{writeErr: errors.New("injected aux write failure")}
	st := state{managed: &managedSession{service: service, log: log}, pendingCompact: pending}
	if err := st.discardPending(); err == nil || st.pendingCompact != pending {
		t.Fatalf("unconfirmed discard: %v, %v", err, st.pendingCompact)
	}
	log.writeErr = nil
	if err := st.discardPending(); err != nil || st.pendingCompact != nil {
		t.Fatalf("confirmed discard: %v, %v", err, st.pendingCompact)
	}
	var saved map[string]string
	if err := json.Unmarshal(log.raw, &saved); err != nil || saved["discarded"] != pending.NodeID() {
		t.Fatalf("discard marker %s: %v", log.raw, err)
	}
	st.chain = conversation.NewChain(nil)
	plan, err := service.preparePending(st.managed.id, st.managed.log, st.chain)
	if err != nil {
		t.Fatal(err)
	}
	st.applyPendingPlan(plan)
	if st.pendingCompact != nil {
		t.Fatalf("recovered a discarded candidate: %+v", st.pendingCompact)
	}
}

func TestBackgroundCompactFailureDiagnostics(t *testing.T) {
	ctx := testContext(t)
	var logs bytes.Buffer
	service, _, root := fileService(t, ctx, Options{
		Logger:    slog.New(slog.NewTextHandler(&logs, nil)),
		Summarize: func(context.Context, CompactRequest) (Summary, error) { return Summary{Text: "PRIVATE-SUMMARY"}, nil },
	})
	const id = "compact-logs"
	seedHistory(t, root, id, `{}`, `{"uuid":"u","role":"user","content":"seed"}`)
	watch := serviceWatcher(t, ctx, service, id, "viewer")
	owner, err := service.hot(id)
	if err != nil {
		t.Fatal(err)
	}
	if err := change(ctx, owner, func(st *state) error {
		turn := Turn{session: owner}
		request, err := st.compactRequest("auto", "request", st.chain.PlanManualCompact(), "")
		if err != nil {
			return err
		}
		turn.startBackground(st, request)
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	if event := awaitEvent(t, ctx, watch, "notice"); event.RequestID != "request" {
		t.Fatal(event)
	}
	if err := change(ctx, owner, func(st *state) error {
		st.pendingCompact = &conversation.PendingCompact{StartUUID: "lost", EndUUID: "lost"}
		log := &pendingCompactLog{MessageLog: st.managed.log}
		st.managed.log = log
		for _, cause := range []error{fs.ErrPermission, storage.ErrSealed, storage.ErrRecoveryRequired} {
			log.writeErr = &fs.PathError{Op: "write", Path: "PRIVATE-PATH", Err: cause}
			st.compactDecision(nil)
		}
		st.clearPending()
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	text := logs.String()
	if strings.Count(text, "Background compact failed") != 4 || strings.Contains(text, "PRIVATE-") || strings.Contains(text, "injected aux") ||
		!strings.Contains(text, "operation=delete_pending kind=storage_error") ||
		!strings.Contains(text, "operation=discard_pending kind=sealed") || !strings.Contains(text, "operation=discard_pending kind=recovery_required") ||
		!strings.Contains(text, "operation=build_pending kind=invalid_summary") || !strings.Contains(text, "operation=discard_pending kind=permission_denied") {
		t.Fatalf("unexpected diagnostics: %s", text)
	}
}
