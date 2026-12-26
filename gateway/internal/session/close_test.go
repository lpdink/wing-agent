package session

import (
	"context"
	"errors"
	"sync"
	"testing"
	"testing/synctest"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestServiceCloseStopsAllOwnersBeforeWaitingForCommit(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := testContext(t)
		store := historyBarrierStore{storage.NewMemory(), `"role":"user"`, make(chan struct{}), make(chan struct{})}
		release := sync.OnceFunc(func() { close(store.release) })
		defer release()
		peerStarted := make(chan *Turn, 1)
		service := coverageService(t, ctx, Options{File: store, Run: func(ctx context.Context, turn *Turn) Result {
			if turn.SessionID() == "writer" {
				return Result{Err: turn.CommitInput(ctx)}
			}
			peerStarted <- turn
			<-ctx.Done()
			<-store.release
			return Result{Err: ctx.Err()}
		}})
		for _, id := range []string{"writer", "peer"} {
			if _, err := service.Create(ctx, CreateOptions{ID: &id}); err != nil {
				t.Fatal(err)
			}
			if err := service.Post(ctx, id, Input{RequestID: id, Content: id}); err != nil {
				t.Fatal(err)
			}
		}
		waitForBarrier(t, ctx, store.entered, "input did not reach the journal")
		writer := service.owner("writer")
		peer := coverageReceive(t, ctx, peerStarted)
		// Both turns stay live regardless of registry iteration order.
		deadline, cancel := context.WithTimeout(ctx, time.Second)
		defer cancel()
		closed := make(chan error, 2)
		go func() { closed <- service.Close(deadline) }()
		synctest.Wait()
		if writer.root.Err() != context.Canceled || peer.context.Err() != context.Canceled || deadline.Err() != nil {
			t.Fatalf("before timeout: writer=%v peer=%v deadline=%v", writer.root.Err(), peer.context.Err(), deadline.Err())
		}
		if _, err := service.reserveKey(ctx, "late"); !errors.Is(err, ErrClosed) {
			t.Fatalf("reservation after shutdown: %v", err)
		}
		if err := coverageReceive(t, ctx, closed); !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("close with blocked owners: %v", err)
		}

		for range 2 {
			go func() { closed <- service.Close(ctx) }()
		}
		synctest.Wait()
		select {
		case err := <-closed:
			t.Fatalf("concurrent retry returned before settlement: %v", err)
		default:
		}
		release()
		for range 2 {
			if err := coverageReceive(t, ctx, closed); err != nil {
				t.Fatal(err)
			}
		}
		for _, owner := range []*Session{writer, peer.session} {
			select {
			case <-owner.done:
			default:
				t.Fatalf("close returned with %s still live", owner.id)
			}
			if err := owner.managed.log.DeleteAux("late"); !errors.Is(err, storage.ErrSealed) {
				t.Fatalf("%s log after close: %v", owner.id, err)
			}
		}
		meta, err := store.LoadMetadata(writer.id)
		if err != nil || meta == nil || meta.Usage == nil || meta.Usage.UserMessages != 1 {
			t.Fatalf("authorized input was not committed and flushed: %+v, %v", meta, err)
		}
	})
}
