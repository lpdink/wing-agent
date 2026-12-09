package app

import (
	"bytes"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

// The session backend exposes append outcomes, not system-call injection. Keep
// a physical tail and a confirmed read boundary in this fault adapter. The
// storage-package test exercises the same cycle with the FileStore's actual
// sync and truncate injection points.
type coverageRecoveryStore struct {
	*storage.FileStore
	id, path string
	mu       sync.Mutex
	fault    bool
	cut      int64
}

type coverageRecoveryLog struct {
	storage.MessageLog
	store *coverageRecoveryStore
}

func (s *coverageRecoveryStore) OpenLog(id string) (storage.MessageLog, error) {
	log, err := s.FileStore.OpenLog(id)
	if err != nil || id != s.id {
		return log, err
	}
	return &coverageRecoveryLog{log, s}, nil
}

func (l *coverageRecoveryLog) AppendBatch(records []json.RawMessage) (storage.WriteResult, error) {
	s := l.store
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.fault {
		if s.cut < 0 {
			info, err := os.Stat(s.path)
			if err != nil {
				return storage.NotCommitted, err
			}
			f, err := os.OpenFile(s.path, os.O_APPEND|os.O_WRONLY, 0)
			if err != nil {
				return storage.NotCommitted, err
			}
			lines := make([][]byte, 0, len(records)+1)
			for _, record := range records {
				lines = append(lines, record)
			}
			lines = append(lines, nil)
			_, writeErr := f.Write(bytes.Join(lines, []byte("\n")))
			err = errors.Join(writeErr, f.Close())
			if err != nil {
				return storage.NotCommitted, err
			}
			s.cut = info.Size()
		}
		return storage.Indeterminate, storage.ErrRecoveryRequired
	}
	if s.cut >= 0 {
		if err := os.Truncate(s.path, s.cut); err != nil {
			return storage.Indeterminate, err
		}
		s.cut = -1
	}
	return l.MessageLog.AppendBatch(records)
}

func (l *coverageRecoveryLog) Scan(yield func(json.RawMessage) bool) error {
	s := l.store
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.cut < 0 {
		return l.MessageLog.Scan(yield)
	}
	data, err := os.ReadFile(s.path)
	if err != nil {
		return err
	}
	for _, row := range bytes.Split(bytes.TrimSpace(data[:s.cut]), []byte("\n")) {
		if !yield(row) {
			break
		}
	}
	return nil
}

func TestCoverageUncertainWriteReceiptsAndTailRecovery(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	const id = "uncertain-coverage"
	var fault *coverageRecoveryStore
	services := coverageSessionServices(func(deps Dependencies, opts *session.Options) {
		fault = &coverageRecoveryStore{FileStore: deps.Storage, id: id, path: filepath.Join(deps.SessionsPath, id, "history.jsonl"), cut: -1}
		opts.File = fault
	})
	h := startCoverageGateway(t, upstream, provider.OpenAI, services)
	h.create(t, id, coverageFields{})
	first, second := h.socket(t, "uncertain-first"), h.socket(t, "uncertain-second")
	h.subscribe(t, first, id)
	first.send(t, coverageMessage(id, "confirmed", "first input"))
	assertCoverageUserTexts(t, coverageReceive(t, requests), "first input")
	first.expect(t, "done", "error")
	confirmed := h.subscribe(t, second, id)["messages"]
	prefix := h.history(t, id)
	fault.mu.Lock()
	fault.fault = true
	fault.mu.Unlock()
	first.send(t, coverageMessage(id, "failed", "uncertain input"))
	for _, client := range []coverageSocket{first, second} {
		forbidden := []string{"user_messages_dropped", "user_message_committed", "turn_started", "sync_session"}
		queued := client.expect(t, "user_message_queued", append(forbidden, "error", "done", "session_history_refreshed")...)
		if queued["origin_request_id"] != "failed" {
			t.Fatalf("queued receipt lacks failed request identity: %v", queued)
		}
		failure := client.expect(t, "error", append(forbidden, "done", "session_history_refreshed")...)
		if failure["request_id"] != "failed" || !strings.Contains(failure["message"].(string), "write outcome unknown") {
			t.Fatalf("write error is missing correlation or outcome: %v", failure)
		}
		done := client.expect(t, "done", append(forbidden, "session_history_refreshed")...)
		if done["request_id"] != "failed" {
			t.Fatalf("done receipt has wrong request identity: %v", done)
		}
		assertCoverageConfirmedRecovery(t, client.expect(t, "session_history_refreshed", forbidden...), confirmed)
	}
	uncertain := h.history(t, id)
	if !bytes.HasPrefix(uncertain, prefix) || !bytes.Contains(uncertain[len(prefix):], []byte("uncertain input")) || len(requests) != 0 {
		t.Fatalf("fixture did not preserve a physical tail without a Provider call: %s", uncertain)
	}
	for _, client := range []coverageSocket{first, second} {
		h.unsubscribe(t, client, id)
	}
	if h.post(t, "release", coverageFields{"session_id": id})["released"] != true {
		t.Fatal("session did not release after uncertain write")
	}
	h.post(t, "resume", coverageFields{"session_id": id})
	assertCoverageConfirmedRecovery(t, h.subscribe(t, first, id), confirmed)
	if got := h.history(t, id); !bytes.Equal(got, uncertain) {
		t.Fatalf("cold resume altered the unconfirmed physical tail: %s", got)
	}
	fault.mu.Lock()
	fault.fault = false
	fault.mu.Unlock()
	h.post(t, "send", coverageMessage(id, "recovered", "next input"))
	assertCoverageUserTexts(t, coverageReceive(t, requests), "first input", "next input")
	first.expect(t, "done", "error", "user_messages_dropped")
	final := h.history(t, id)
	if !bytes.HasPrefix(final, prefix) || bytes.Contains(final, []byte("uncertain input")) || !bytes.Contains(final, []byte("next input")) {
		t.Fatalf("history after first successful append: %s", final)
	}
}

func assertCoverageConfirmedRecovery(t *testing.T, frame coverageFields, confirmed any) {
	t.Helper()
	if frame["status"] != "idle" || !reflect.DeepEqual(frame["messages"], confirmed) || !reflect.DeepEqual(frame["pending_user_messages"], []any{}) {
		t.Fatalf("snapshot does not show the idle confirmed prefix: %+v", frame)
	}
}
