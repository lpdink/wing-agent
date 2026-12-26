package httpapi

import (
	"context"
	"encoding/json"
	"fmt"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"
)

type changingListSource struct {
	started chan struct{}
	finish  chan struct{}
	scans   atomic.Int32
}

func (s *changingListSource) ListRows(ctx context.Context) ([]SessionListRow, error) {
	if s.scans.Add(1) == 1 {
		close(s.started)
	}
	select {
	case <-s.finish:
		return []SessionListRow{{ID: "s", Status: "idle"}}, nil
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

func (*changingListSource) ListRow(context.Context, string) (*SessionListRow, error) {
	return &SessionListRow{ID: "s", Status: "working"}, nil
}

func TestFirstListSnapshotDeliversChangesFromItsScan(t *testing.T) {
	source := &changingListSource{started: make(chan struct{}), finish: make(chan struct{})}
	s, server := testServer(t, Options{SessionList: source})
	client := dial(t, server.URL+"/ws", nil)
	var hello ConnectResponse
	readWS(t, client, &hello)
	c := s.Client(hello.ClientID)
	done := make(chan error, 1)
	go func() {
		value, err := s.list.subscription(t.Context(), c, 1, hello.SessionListToken, true)
		if snapshot, ok := value.(SessionListSnapshot); err == nil && (!ok || len(snapshot.Sessions) != 1 || snapshot.Sessions[0].Status != "idle") {
			err = fmt.Errorf("snapshot: %+v", value)
		}
		done <- err
	}()
	select {
	case <-source.started:
	case <-time.After(time.Second):
		t.Fatal("list snapshot did not start")
	}
	s.SessionChanged("s")
	s.ArchiveChanged()
	close(source.finish)
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("list snapshot did not finish")
	}
	var frame SessionListChanged
	readWS(t, client, &frame)
	if source.scans.Load() != 1 || frame.Generation != 1 || frame.Seq != 1 || !frame.ArchiveChanged ||
		len(frame.Upsert) != 1 || frame.Upsert[0].Status != "working" {
		t.Fatalf("scans %d, change %+v", source.scans.Load(), frame)
	}
}

type listRead struct {
	ctx     context.Context
	release chan struct{}
}

type gatedListReads chan listRead

func (gatedListReads) ListRows(context.Context) ([]SessionListRow, error) { return nil, nil }

func (reads gatedListReads) ListRow(ctx context.Context, id string) (*SessionListRow, error) {
	read := listRead{ctx, make(chan struct{})}
	reads <- read
	<-read.release
	return &SessionListRow{ID: id}, nil
}

func TestListShutdownJoinsBatchesAcrossResets(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		reads := make(gatedListReads)
		s := &Server{list: newListWatch(reads)}
		c := &Client{ctx: t.Context(), ready: true, stats: &s.wsStats}
		token := s.list.attach(c)
		start := func(generation int64, id string) listRead {
			t.Helper()
			if _, err := s.list.subscription(t.Context(), c, generation, token, true); err != nil {
				t.Fatal(err)
			}
			s.SessionChanged(id)
			return <-reads
		}
		first := start(1, "first")
		s.ResetSessionList()
		second := start(2, "second")
		s.ResetSessionList()
		current := start(3, "current")
		if first.ctx.Err() == nil || second.ctx.Err() == nil || current.ctx.Err() != nil {
			t.Error("reset did not isolate batch cancellation")
		}
		close(second.release)
		synctest.Wait()
		close(current.release)
		synctest.Wait()
		var frame SessionListChanged
		if len(c.out) != 3 || json.Unmarshal(c.out[2].frames[0], &frame) != nil ||
			frame.Type != "session_list_changed" || frame.Generation != 3 || frame.Seq != 1 ||
			len(frame.Upsert) != 1 || frame.Upsert[0].ID != "current" {
			t.Errorf("expected only two resets and the new change, got %d frames, change %+v", len(c.out), frame)
		}
		s.SessionChanged("last")
		last := <-reads
		s.Close()
		if last.ctx.Err() == nil {
			t.Error("Close did not cancel the current batch")
		}
		done := make(chan struct{})
		go func() {
			s.WaitListFlushes()
			close(done)
		}()
		close(last.release)
		synctest.Wait()
		select {
		case <-done:
			t.Error("shutdown skipped a batch canceled by reset")
		default:
		}
		close(first.release)
		<-done
		if len(c.out) != 3 {
			t.Error("emitted a frame after shutdown")
		}
	})
}
