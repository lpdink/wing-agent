package session

import (
	"context"
	"errors"
	"sync"
	"testing"
	"testing/synctest"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestCommitInFlightBlocksConflictingWritesAndDelaysFork(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := testContext(t)
		memory := storage.NewMemory()
		store := struct {
			historyBarrierStore
			forkStager
		}{historyBarrierStore{memory, `"role":"assistant"`, make(chan struct{}), make(chan struct{})}, memory}
		release := sync.OnceFunc(func() { close(store.release) })
		defer release()
		started := make(chan *Turn, 1)
		answer := []conversation.Message{{
			Role:   conversation.RoleAssistant,
			Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "answer"}},
		}}
		service := coverageService(t, ctx, Options{File: store, Run: func(ctx context.Context, turn *Turn) Result {
			if err := turn.CommitInput(ctx); err != nil {
				return Result{Err: err}
			}
			started <- turn
			return Result{Err: turn.Commit(ctx, answer)}
		}})
		const id = "committing"
		if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
			t.Fatal(err)
		}
		if err := service.Post(ctx, id, Input{RequestID: "request", Content: "question"}); err != nil {
			t.Fatal(err)
		}
		turn := coverageReceive(t, ctx, started)
		waitForBarrier(t, ctx, store.entered, "assistant append did not start")
		if ok, err := turn.Steer(ctx); ok || !errors.Is(err, errCommitInFlight) {
			t.Fatalf("steer during commit: %v, %v", ok, err)
		}
		if err := turn.Commit(ctx, answer); !errors.Is(err, errCommitInFlight) {
			t.Fatalf("second commit: %v", err)
		}
		if err := turn.Emit(ctx, "error", "conflict"); !errors.Is(err, errCommitInFlight) {
			t.Fatalf("durable event during commit: %v", err)
		}
		if _, err := service.Update(ctx, id, UpdateOptions{Tools: &[]string{}}); !errors.Is(err, ErrBusy) {
			t.Fatalf("tool change during commit: %v", err)
		}

		forked := make(chan ForkResult, 1)
		go func() {
			branch, err := service.Fork(ctx, id, "current")
			if err != nil {
				t.Errorf("fork: %v", err)
			}
			forked <- branch
		}()
		synctest.Wait()
		select {
		case <-forked:
			t.Fatal("fork returned before commit")
		default:
		}
		release()
		messages := coverageReceive(t, ctx, forked).Session.Messages
		if len(messages) != 2 || messages[0].Text() != "question" || messages[1].Text() != "answer" {
			t.Fatalf("fork after commit: %+v", messages)
		}
	})
}
