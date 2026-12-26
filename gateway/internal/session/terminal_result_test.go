package session

import (
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestTerminalAppendFailureSettlesWithFailedResult(t *testing.T) {
	for _, tc := range []struct {
		name                                     string
		faults                                   []storage.WriteResult
		attempts                                 int32
		confirmed, uncertain, publicationUnknown bool
	}{
		{"retry_reports_failure", []storage.WriteResult{storage.NotCommitted}, 2, true, false, false},
		{"unwritable_report", []storage.WriteResult{storage.NotCommitted, storage.NotCommitted}, 2, false, false, false},
		{"uncertain_completion", []storage.WriteResult{storage.Indeterminate}, 1, false, true, false},
		{"uncertain_failure_report", []storage.WriteResult{storage.NotCommitted, storage.Indeterminate}, 2, false, true, false},
		{"unknown_publication", []storage.WriteResult{storage.Indeterminate}, 1, false, true, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if tc.faults[0] == storage.NotCommitted && os.Geteuid() == 0 {
				t.Skip("root can write a read-only history file")
			}
			ctx := testContext(t)
			const id, failed = "terminal-outcome", "failed"
			root := t.TempDir()
			file, err := storage.NewFile(root)
			if err != nil {
				t.Fatal(err)
			}
			store := &terminalWriteFaultStore{FileStore: file, path: filepath.Join(root, id, "history.jsonl"), request: failed, faults: tc.faults, publicationUnknown: tc.publicationUnknown}
			config := serviceConfig(t)
			observed := make(chan Event, 1)
			service := NewService(ctx, Options{
				File: store, Config: func() *settings.Config { return config },
				Run: func(ctx context.Context, turn *Turn) Result {
					if err := turn.CommitInput(ctx); err != nil {
						return Result{Err: err}
					}
					answer := "answer for " + turn.RequestID
					err := turn.Commit(ctx, []conversation.Message{{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: answer}}}})
					return Result{Text: answer, Rounds: 1, Err: err}
				},
				OnEvent: func(event Event) {
					if event.Type == "turn_result" && event.RequestID == failed {
						observed <- event
					}
				},
			})
			closeLifecycleService(t, service)
			if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
				t.Fatal(err)
			}
			events := serviceWatcher(t, ctx, service, id, "first")
			if err := service.Post(ctx, id, Input{RequestID: "seed", Content: "confirmed input"}); err != nil {
				t.Fatal(err)
			}
			awaitEvent(t, ctx, events, "done")
			prefix, err := os.ReadFile(store.path)
			if err != nil {
				t.Fatal(err)
			}
			if err := service.Post(ctx, id, Input{RequestID: failed, Content: "input before terminal fault"}); err != nil {
				t.Fatal(err)
			}
			subtype := "error_during_execution"
			if tc.publicationUnknown {
				subtype = "outcome_unknown"
			}
			check := func(event Event) {
				t.Helper()
				result := event.Data.(Result)
				if event.RequestID != failed || event.WillRunAgain || result.Subtype != subtype || result.Text != "" || result.Err == nil || result.Rounds != 1 {
					t.Fatalf("incorrect failure settlement: %+v", event)
				}
				if errors.Is(result.Err, ErrUncertainHistory) != tc.uncertain || (event.UUID != "") != tc.confirmed {
					t.Fatalf("incorrect durability or uncertainty: %+v", event)
				}
			}
			if !tc.publicationUnknown {
				check(awaitEvent(t, ctx, observed, "turn_result"))
			}
			check(awaitEvent(t, ctx, events, "turn_result"))
			fault := nextEvent(t, ctx, events, "error")
			if fault.RequestID != failed || (fault.UUID != "") != tc.confirmed || strings.Contains(fault.Data.(string), "write outcome unknown") != tc.uncertain {
				t.Fatalf("incorrect history write error: %+v", fault)
			}
			check(nextEvent(t, ctx, events, "done"))
			if tc.publicationUnknown && len(observed) != 0 {
				t.Fatal("observer received an unsettled outcome")
			}
			if tc.uncertain {
				refresh := nextEvent(t, ctx, events, "session_history_refreshed").Data.(Snapshot)
				if refresh.Status != "idle" || len(refresh.Pending) != 0 || len(refresh.Messages) != 4 {
					t.Fatalf("incorrect confirmed refresh: %+v", refresh)
				}
			}
			if attempts := store.attempts.Load(); attempts != tc.attempts {
				t.Fatalf("terminal writes = %d, want %d", attempts, tc.attempts)
			}
			if data, err := os.ReadFile(store.path); err != nil || !strings.HasPrefix(string(data), string(prefix)) {
				t.Fatalf("changed confirmed history: %v", err)
			}
			meta, err := file.LoadMetadata(id)
			last := "error_during_execution"
			if tc.publicationUnknown {
				last = "success"
			}
			if err != nil || meta == nil || value(meta.LastTurnSubtype) != last {
				t.Fatalf("last reported result: %+v, %v", meta, err)
			}
			reader, err := file.OpenLog(id)
			if err != nil {
				t.Fatal(err)
			}
			defer reader.Seal()
			rows, err := readPublicationRows(reader, failed, isTerminalEvent)
			if err != nil {
				t.Fatal(err)
			}
			if tc.confirmed {
				if len(rows) != 3 || rows[0].Type != "turn_result" || rows[1].Type != "error" || rows[2].Type != "done" {
					t.Fatalf("confirmed failure report: %+v", rows)
				}
			} else if len(rows) != 0 {
				t.Fatalf("unexpected durable report: %+v", rows)
			}
			service.Unsubscribe(ctx, id, "first")
			if freed, err := service.Release(ctx, id); err != nil || !freed.Released {
				t.Fatalf("failed turn couldn't release: %+v, %v", freed, err)
			}
			cold, err := service.Resume(ctx, id, Override{})
			if err != nil {
				t.Fatal(err)
			}
			var messages []string
			for _, message := range cold.Messages {
				messages = append(messages, message.Text())
			}
			if !slices.Equal(messages, []string{"confirmed input", "answer for seed", "input before terminal fault", "answer for failed"}) {
				t.Fatalf("cold lost committed messages: %v", messages)
			}
			retry := serviceWatcher(t, ctx, service, id, "retry")
			if err := service.Post(ctx, id, Input{RequestID: "retry", Content: "continue"}); err != nil {
				t.Fatal(err)
			}
			if done := awaitEvent(t, ctx, retry, "done"); done.RequestID != "retry" || done.UUID == "" || done.Data.(Result).Err != nil {
				t.Fatalf("retry failed: %+v", done)
			}
		})
	}
}

type terminalWriteFaultStore struct {
	*storage.FileStore
	path, request      string
	faults             []storage.WriteResult
	attempts           atomic.Int32
	publicationUnknown bool
}

func (s *terminalWriteFaultStore) OpenLog(id string) (storage.MessageLog, error) {
	log, err := s.FileStore.OpenLog(id)
	if err != nil {
		return nil, err
	}
	return terminalWriteFaultLog{log, s}, nil
}

type terminalWriteFaultLog struct {
	storage.MessageLog
	store *terminalWriteFaultStore
}

func (l terminalWriteFaultLog) AppendBatch(records []json.RawMessage) (storage.WriteResult, error) {
	s := l.store
	for _, raw := range records {
		var row publicationRow
		if err := json.Unmarshal(raw, &row); err != nil {
			return storage.NotCommitted, err
		}
		if row.Type != "turn_result" || row.RequestID != s.request {
			continue
		}
		attempt := int(s.attempts.Add(1))
		if attempt > len(s.faults) {
			break
		}
		if s.faults[attempt-1] == storage.Indeterminate {
			if s.publicationUnknown {
				return storage.Indeterminate, storage.ErrAppendPublicationUnknown
			}
			return storage.Indeterminate, storage.ErrRecoveryRequired
		}
		if err := os.Chmod(s.path, 0o400); err != nil {
			panic(err)
		}
		outcome, err := l.MessageLog.AppendBatch(records)
		if restoreErr := os.Chmod(s.path, 0o600); restoreErr != nil {
			panic(restoreErr)
		}
		if outcome != storage.NotCommitted || !errors.Is(err, fs.ErrPermission) {
			panic("FileStore did not reject the read-only append")
		}
		return outcome, err
	}
	return l.MessageLog.AppendBatch(records)
}

func TestColdMetadataAdvancesOnlyForANewerConfirmedResult(t *testing.T) {
	for _, tc := range []struct{ metadataTime, want string }{
		{"2025-01-01T00:00:00", "success"},
		{"2025-01-03T00:00:00", "error_during_execution"},
	} {
		t.Run(tc.want, func(t *testing.T) {
			ctx := testContext(t)
			service, file, root := fileService(t, ctx, Options{})
			const id = "confirmed-cold-turn"
			seedHistory(t, root, id, `{"last_turn_end":"`+tc.metadataTime+`","last_turn_subtype":"error_during_execution"}`,
				`{"uuid":"u","role":"user","content":"first"}`,
				`{"uuid":"r","parent_uuid":"u","role":"event","type":"turn_result","subtype":"success","ts":"2025-01-02T00:00:00"}`)
			cold, err := service.Resume(ctx, id, Override{})
			if err != nil || len(cold.Replay) != 1 || cold.Replay[0].TurnResult == nil || value(cold.Metadata.LastTurnSubtype) != tc.want {
				t.Fatalf("cold result: %+v, %v", cold, err)
			}
			meta, err := file.LoadMetadata(id)
			if err != nil || meta == nil || value(meta.LastTurnSubtype) != tc.want {
				t.Fatalf("durable completion metadata: %+v, %v", meta, err)
			}
		})
	}
}
