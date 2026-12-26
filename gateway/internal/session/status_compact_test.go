package session

import (
	"encoding/json"
	"errors"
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
	st.loadPending()
	if st.pendingCompact != nil {
		t.Fatalf("recovered a discarded candidate: %+v", st.pendingCompact)
	}
}
