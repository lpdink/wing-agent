package session

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
	"testing/synctest"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func TestCancelForkWaitingForInputLeavesParentCommitIntact(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := testContext(t)
		memory := storage.NewMemory()
		store := struct {
			historyBarrierStore
			forkStager
		}{historyBarrierStore{memory, `"role":"user"`, make(chan struct{}), make(chan struct{})}, memory}
		release := sync.OnceFunc(func() { close(store.release) })
		defer release()
		service := coverageService(t, ctx, Options{
			File: store,
			Run:  func(ctx context.Context, turn *Turn) Result { return Result{Err: turn.CommitInput(ctx)} },
		})
		const id = "fork-during-input"
		if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
			t.Fatal(err)
		}
		events := serviceWatcher(t, ctx, service, id, "reader")
		if err := service.Post(ctx, id, Input{RequestID: "original", Content: "confirmed once"}); err != nil {
			t.Fatal(err)
		}
		waitForBarrier(t, ctx, store.entered, "input was not being committed")
		request, cancel := context.WithCancel(ctx)
		defer cancel()
		result := make(chan error, 1)
		go func() { _, err := service.Fork(request, id, "current"); result <- err }()
		synctest.Wait()
		cancel()
		if err := coverageReceive(t, ctx, result); !errors.Is(err, context.Canceled) {
			t.Fatalf("waiting fork: %v", err)
		}
		if _, err := service.Rewind(ctx, id, "uncommitted"); !errors.Is(err, ErrBusy) {
			t.Fatalf("rewind while committing: %v", err)
		}
		release()
		commit := coverageEvent(t, ctx, events, "user_message_committed", "error").Data.(InputCommit)
		coverageEvent(t, ctx, events, "done", "error", "user_message_committed")
		rows, err := service.List(ctx, ListFilter{})
		if err != nil || len(rows) != 1 || rows[0].ID != id {
			t.Fatalf("cancelled fork published child: %+v, %v", rows, err)
		}
		retry, err := service.Fork(ctx, id, "current")
		if err != nil || len(retry.Session.Messages) != 1 ||
			retry.Session.Messages[0].UUID == commit.Message.UUID || retry.Session.Messages[0].Text() != "confirmed once" {
			t.Fatalf("retry: %+v, %v", retry.Session.Messages, err)
		}
	})
}

func TestInterruptedTurnRejectsLateSummaryLaunch(t *testing.T) {
	ctx := testContext(t)
	prepared := make(chan struct{})
	late := make(chan error, 2)
	service, _, root := fileService(t, ctx, Options{
		Config: coverageCompactionConfig(t),
		Run: func(run context.Context, turn *Turn) Result {
			if err := turn.CommitInput(run); err != nil {
				return Result{Err: err}
			}
			if err := turn.PrepareContext(run); err != nil {
				return Result{Err: err}
			}
			close(prepared)
			<-run.Done()
			// Provider callbacks may arrive on a context that outlives the turn.
			late <- turn.StartPreparedCompaction(ctx)
			late <- turn.PrepareContext(ctx)
			return Result{Err: run.Err()}
		},
		Summarize: func(context.Context, CompactRequest) (Summary, error) {
			t.Error("launched a summary after interruption")
			return Summary{}, context.Canceled
		},
	})
	const id = "interrupted-preparation"
	seedHistory(t, root, id, `{}`, `{"uuid":"u","role":"user","content":"`+strings.Repeat("history ", 60)+`"}`)
	events := serviceWatcher(t, ctx, service, id, "reader")
	if err := service.Post(ctx, id, Input{RequestID: "turn", Content: "retained"}); err != nil {
		t.Fatal(err)
	}
	waitForBarrier(t, ctx, prepared, "turn never prepared context")
	if _, err := service.Compact(ctx, id, ""); !errors.Is(err, ErrBusy) {
		t.Fatalf("manual compact during turn: %v", err)
	}
	if err := service.Interrupt(ctx, id); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		if err := coverageReceive(t, ctx, late); !errors.Is(err, context.Canceled) {
			t.Fatalf("late callback: %v", err)
		}
	}
	coverageEvent(t, ctx, events, "interrupted", "session_history_refreshed", "error")
	branch, err := service.Fork(ctx, id, "current")
	if err != nil || len(branch.Session.Messages) != 2 || branch.Session.Messages[1].Text() != "retained" ||
		len(branch.Session.Events) != 1 || string(branch.Session.Events[0]["type"]) != `"interrupted"` {
		t.Fatalf("fork after interruption: %+v, %+v, %v", branch.Session.Messages, branch.Session.Events, err)
	}
}

func TestStaleManualSummaryCannotReplaceNewerContext(t *testing.T) {
	ctx := testContext(t)
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	started, finish := make(chan struct{}), make(chan struct{})
	unavailable := errors.New("summarizer temporarily unavailable")
	service, _, root := fileService(t, ctx, Options{
		Tools: registry,
		Summarize: func(ctx context.Context, request CompactRequest) (Summary, error) {
			switch request.Instruction {
			case "old":
				close(started)
				select {
				case <-finish:
				case <-ctx.Done():
					return Summary{}, ctx.Err()
				}
				return Summary{Text: "<summary>stale</summary>"}, nil
			case "offline":
				return Summary{}, unavailable
			}
			messages := request.Work.Request(request.Execution.System.Compose(), request.Instruction)
			if len(messages) != 4 || messages[2].Sender != conversation.SenderSystem {
				t.Errorf("retry lost updated context: %+v", messages)
			}
			return Summary{Text: "<summary>updated</summary>"}, nil
		},
	})
	const id = "summary-after-change"
	seedHistory(t, root, id, `{}`, `{"uuid":"first","role":"user","content":"keep this"}`)
	events := serviceWatcher(t, ctx, service, id, "reader")
	result := make(chan error, 1)
	go func() { _, err := service.Compact(ctx, id, "old"); result <- err }()
	waitForBarrier(t, ctx, started, "summary did not start")
	changed, err := service.Update(ctx, id, UpdateOptions{Tools: &[]string{"Read"}})
	if err != nil || len(changed.Messages) != 2 {
		t.Fatalf("updated window: %+v, %v", changed.Messages, err)
	}
	close(finish)
	if err := coverageReceive(t, ctx, result); !errors.Is(err, ErrBusy) || !errors.Is(err, conversation.ErrCompactionAborted) {
		t.Fatalf("stale summary: %v", err)
	}
	if _, err := service.Compact(ctx, id, "offline"); !errors.Is(err, unavailable) {
		t.Fatalf("failed retry: %v", err)
	}
	before, err := service.Get(ctx, id)
	if err != nil || !reflect.DeepEqual(before.Messages, changed.Messages) || len(before.Events) != 0 {
		t.Fatalf("uncommitted compact changed replay: %+v, %v", before.Replay, err)
	}
	if _, err := service.Compact(ctx, id, "retry"); err != nil {
		t.Fatal(err)
	}
	coverageEvent(t, ctx, events, "compact_done", "error")
	after, err := service.Get(ctx, id)
	if err != nil || len(after.Messages) != 1 || after.Messages[0].UnzipLastUUID != changed.Messages[1].UUID ||
		after.Messages[0].Text() != "[Compact] updated\n\n<last-user-message>\nkeep this\n</last-user-message>" ||
		len(after.Events) != 1 || string(after.Events[0]["type"]) != `"compact_done"` {
		t.Fatalf("summary retry: %+v, %v", after.Replay, err)
	}
}

func TestBrokenParentBlocksRewindUntilForkRepairsTheRoot(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "detached-root"
	seedHistory(t, root, id, `{}`,
		`{"uuid":"before","role":"user","content":"old"}`,
		`{"uuid":"broken","parent_uuid":"before","role":"assistant","content_blocks":[{"type":"tool_use","id":"call","name":"Read","input_error":42}]}`,
		`{"uuid":"entry","parent_uuid":"broken","role":"event","type":"turn_started"}`,
		`{"uuid":"after","parent_uuid":"entry","role":"user","content":"new","media":[{"id":"`+strings.Repeat("b", 64)+`","mime":"image/png","width":3,"height":2,"bytes":88}]}`)
	if _, err := service.Fork(ctx, id, "current"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("cold fork: %v", err)
	}
	if _, err := service.Rewind(ctx, id, "after"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("cold rewind: %v", err)
	}
	if _, err := service.Compact(ctx, id, ""); !errors.Is(err, ErrNotFound) {
		t.Fatalf("cold compact: %v", err)
	}
	initial, err := service.Resume(ctx, id, Override{})
	if err != nil || len(initial.Messages) != 1 || initial.Messages[0].UUID != "after" || len(initial.Messages[0].Media) != 1 {
		t.Fatalf("active suffix: %+v, %v", initial.Messages, err)
	}
	path := filepath.Join(root, id, "history.jsonl")
	before, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	for _, target := range []string{"broken", "entry", "after"} {
		if draft, err := service.Rewind(ctx, id, target); !errors.Is(err, ErrInvalidInput) || draft != nil {
			t.Fatalf("rewind to %q: %v, %v", target, draft, err)
		}
	}
	branch, err := service.Fork(ctx, id, "current")
	if err != nil || len(branch.Session.Messages) != 1 ||
		!reflect.DeepEqual(branch.Session.Messages[0].Media, initial.Messages[0].Media) {
		t.Fatalf("fork: %+v, %v", branch.Session.Messages, err)
	}
	draft, err := service.Rewind(ctx, branch.Session.ID, branch.Session.Messages[0].UUID)
	if err != nil || value(draft) != "new" {
		t.Fatalf("repaired root: %v, %v", draft, err)
	}
	data, err := os.ReadFile(path)
	if err != nil || !bytes.Equal(before, data) {
		t.Fatalf("parent rewritten: %s, %v", data, err)
	}
}

func TestCompactDeadlineKeepsQueuedInputAndExcludesLateSummary(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := testContext(t)
		started := make(chan struct{})
		outcomes := make(chan string, 2)
		service, _, root := fileService(t, ctx, Options{
			Summarize: func(work context.Context, _ CompactRequest) (Summary, error) {
				close(started)
				<-work.Done()
				return Summary{Text: "<summary>too late</summary>"}, nil
			},
			OnCompactionOutcome: func(mode, outcome string) { outcomes <- mode + "/" + outcome },
		})
		const id = "expired-summary"
		seedHistory(t, root, id, `{}`, `{"uuid":"seed","role":"user","content":"original"}`)
		events := serviceWatcher(t, ctx, service, id, "watch")
		request, cancel := context.WithTimeout(ctx, time.Second)
		defer cancel()
		result := make(chan error, 1)
		go func() { _, err := service.Compact(request, id, ""); result <- err }()
		waitForBarrier(t, ctx, started, "no summary request")
		if err := service.Post(ctx, id, Input{RequestID: "next", Content: "after deadline"}); err != nil {
			t.Fatal(err)
		}
		coverageEvent(t, ctx, events, "user_message_queued", "error", "compact_done")
		if err := coverageReceive(t, ctx, result); !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("expired request: %v", err)
		}
		if got := coverageReceive(t, ctx, outcomes); got != "manual/cancelled" {
			t.Fatal(got)
		}
		done := coverageEvent(t, ctx, events, "done", "error", "compact_done", "interrupted")
		if done.RequestID != "next" || done.Data.(Result).Err != nil {
			t.Fatalf("queued turn: %+v", done)
		}
		service.Unsubscribe(ctx, id, "watch")
		if released, err := service.Release(ctx, id); err != nil || !released.Released {
			t.Fatalf("release: %+v, %v", released, err)
		}
		cold, err := service.Resume(ctx, id, Override{})
		if err != nil || len(cold.Messages) != 2 || cold.Messages[0].UUID != "seed" ||
			cold.Messages[1].Text() != "after deadline" || len(cold.Events) != 0 {
			t.Fatalf("history after deadline: %+v, %+v, %v", cold.Replay, cold.Events, err)
		}
	})
}
