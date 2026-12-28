package session

import (
	"context"
	"errors"
	"reflect"
	"slices"
	"strings"
	"testing"
	"testing/synctest"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestPrepareContextRetriesPendingSummaryAfterUncertainAppend(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	const id = "pending-retry"
	seedHistory(t, root, id, `{}`, `{"uuid":"u","role":"user","content":"seed"}`)
	log, err := file.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	pending := conversation.PendingCompact{StartUUID: "u", EndUUID: "u", CompactContent: "[Compact] retained"}
	raw, err := conversation.EncodePendingCompact(pending)
	if err != nil {
		t.Fatal(err)
	}
	if err := log.WriteAux(conversation.PendingCompactKey, raw); err != nil {
		t.Fatal(err)
	}
	store := &faultStore{Backend: file}
	attempts := make(chan *Turn, 1)
	finish := make(chan struct{})
	service := coverageService(t, ctx, Options{
		File: store, Config: coverageCompactionConfig(t),
		Run: func(ctx context.Context, turn *Turn) Result {
			if err := turn.CommitInput(ctx); err != nil {
				return Result{Err: err}
			}
			// The next model response crosses the application threshold inside this turn.
			assistant := conversation.Message{
				Role: conversation.RoleAssistant, Usage: &conversation.Usage{PromptTokens: 150},
				Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "answer"}},
			}
			if err := turn.Commit(ctx, []conversation.Message{assistant}); err != nil {
				return Result{Err: err}
			}
			attempts <- turn
			select {
			case <-finish:
			case <-ctx.Done():
			}
			return Result{Text: "done"}
		},
		Summarize: func(context.Context, CompactRequest) (Summary, error) {
			t.Error("regenerated saved summary")
			return Summary{}, errors.New("unexpected generation")
		},
	})
	watch := serviceWatcher(t, ctx, service, id, "reader")
	if err := service.Post(ctx, id, Input{RequestID: "continue", Content: "continue"}); err != nil {
		t.Fatal(err)
	}
	turn := coverageReceive(t, ctx, attempts)
	coverageEvent(t, ctx, watch, "turn_started", "session_history_refreshed", "error")
	before, err := turn.History(ctx)
	if err != nil || len(before) != 3 {
		t.Fatalf("initial history: %+v, %v", before, err)
	}
	store.enabled.Store(true)
	if err := turn.PrepareContext(ctx); !errors.Is(err, ErrUncertainHistory) {
		t.Fatalf("prepare: %v", err)
	}
	if got, err := turn.History(ctx); err != nil || !reflect.DeepEqual(got, before) {
		t.Fatalf("failed preparation mutated chain: %+v, %v", got, err)
	}
	if aux, err := log.ReadAux(conversation.PendingCompactKey); err != nil || len(aux) == 0 {
		t.Fatalf("lost candidate: %s, %v", aux, err)
	}
	store.enabled.Store(false)
	if err := turn.PrepareContext(ctx); err != nil {
		t.Fatal(err)
	}
	refresh := nextEvent(t, ctx, watch, "session_history_refreshed").Data.(Snapshot)
	if len(refresh.Messages) != 3 || refresh.Messages[0].UUID != pending.NodeID() ||
		refresh.Messages[1].Text() != "continue" || refresh.Messages[2].Text() != "answer" || refresh.Stats.Anchor != nil {
		t.Fatalf("applied summary: %+v", refresh.Messages)
	}
	if aux, err := log.ReadAux(conversation.PendingCompactKey); err != nil || len(aux) != 0 {
		t.Fatalf("candidate after apply: %s, %v", aux, err)
	}
	close(finish)
	coverageEvent(t, ctx, watch, "done", "session_history_refreshed", "error")
}

func prepareAndStartSummary(ctx context.Context, turn *Turn) Result {
	if err := turn.CommitInput(ctx); err != nil {
		return Result{Err: err}
	}
	if err := turn.PrepareContext(ctx); err != nil {
		return Result{Err: err}
	}
	return Result{Err: turn.StartPreparedCompaction(ctx)}
}

func TestRewindDiscardsSummaryFinishingOnOldBranch(t *testing.T) {
	ctx := testContext(t)
	allow := make(chan struct{})
	outcomes := make(chan string, 2)
	service, store, root := fileService(t, ctx, Options{
		Config: coverageCompactionConfig(t), Run: prepareAndStartSummary,
		Summarize: func(ctx context.Context, _ CompactRequest) (Summary, error) {
			select {
			case <-allow:
				return Summary{Text: "<summary>old branch</summary>"}, nil
			case <-ctx.Done():
				return Summary{}, ctx.Err()
			}
		},
		OnCompactionOutcome: func(mode, outcome string) { outcomes <- mode + "/" + outcome },
	})
	const id = "late-summary"
	seedHistory(t, root, id, `{}`, `{"uuid":"root","role":"user","content":"`+strings.Repeat("earlier ", 50)+`"}`)
	events := serviceWatcher(t, ctx, service, id, "reader")
	if err := service.Post(ctx, id, Input{RequestID: "old", Content: "old"}); err != nil {
		t.Fatal(err)
	}
	coverageEvent(t, ctx, events, "done", "error")
	if draft, err := service.Rewind(ctx, id, "root"); err != nil || value(draft) != strings.Repeat("earlier ", 50) {
		t.Fatalf("rewind: %v, %v", draft, err)
	}
	close(allow)
	if outcome := coverageReceive(t, ctx, outcomes); outcome != "auto/discarded" {
		t.Fatal(outcome)
	}
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	if aux, err := log.ReadAux(conversation.PendingCompactKey); err != nil || len(aux) != 0 {
		t.Fatalf("stale summary: %s, %v", aux, err)
	}
	if err := service.Post(ctx, id, Input{RequestID: "new", Content: "new"}); err != nil {
		t.Fatal(err)
	}
	coverageEvent(t, ctx, events, "done", "error", "session_history_refreshed")
	after, err := service.Get(ctx, id)
	if err != nil || len(after.Messages) != 2 || after.Messages[0].Text() != "[rewind_to_root]" ||
		after.Messages[1].Text() != "new" {
		t.Fatalf("continued on stale branch: %+v, %v", after.Messages, err)
	}
}

func TestBackgroundFailuresWarnOnceUntilCandidateRecovers(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := testContext(t)
		outcomes := make(chan string, 8)
		service, _, root := fileService(t, ctx, Options{
			Config: coverageCompactionConfig(t),
			Run:    prepareAndStartSummary,
			Summarize: func(_ context.Context, req CompactRequest) (Summary, error) {
				switch req.RequestID {
				case "invalid":
					return Summary{Text: "no wrapper"}, nil
				case "recover":
					return Summary{Text: "<summary>recovered facts</summary>"}, nil
				default:
					return Summary{}, errors.New("provider offline")
				}
			},
			OnCompactionOutcome: func(mode, outcome string) { outcomes <- mode + "/" + outcome },
		})
		const id = "background-retry"
		seedHistory(t, root, id, `{}`, `{"uuid":"u","role":"user","content":"`+strings.Repeat("seed ", 80)+`"}`)
		watch := serviceWatcher(t, ctx, service, id, "reader")
		var warnings, refreshes []string
		for _, request := range []string{"offline", "invalid", "recover", "apply", "again"} {
			if err := service.Post(ctx, id, Input{RequestID: request, Content: strings.Repeat(request, 50)}); err != nil {
				t.Fatal(err)
			}
			synctest.Wait()
			var completed bool
			for len(watch) > 0 {
				e := <-watch
				switch e.Type {
				case "notice":
					if e.Data.(map[string]any)["level"] != "warning" {
						t.Fatalf("unexpected notice: %+v", e)
					}
					warnings = append(warnings, e.RequestID)
				case "session_history_refreshed":
					refreshes = append(refreshes, e.RequestID)
				case "done":
					completed = e.RequestID == request && e.Data.(Result).Err == nil
				case "error":
					t.Fatalf("main turn failed: %+v", e)
				}
			}
			if !completed {
				t.Fatalf("no successful completion for %s", request)
			}
		}
		if !slices.Equal(warnings, []string{"offline", "again"}) || !slices.Equal(refreshes, []string{"apply"}) {
			t.Fatalf("warning episodes %v, history refreshes %v", warnings, refreshes)
		}
		for _, want := range []string{"auto/failed", "auto/failed", "auto/applied", "auto/failed"} {
			if got := coverageReceive(t, ctx, outcomes); got != want {
				t.Fatalf("outcome %s, want %s", got, want)
			}
		}
		snap, err := service.Get(ctx, id)
		if err != nil || len(snap.Messages) != 4 || !strings.HasPrefix(snap.Messages[0].Text(), "[Compact] recovered facts") {
			t.Fatalf("recovered history: %+v, %v", snap.Messages, err)
		}
		for i, request := range []string{"recover", "apply", "again"} {
			if got := snap.Messages[i+1].Text(); got != strings.Repeat(request, 50) {
				t.Fatalf("tail %d: got %q, want %s input", i, got, request)
			}
		}
	})
}
