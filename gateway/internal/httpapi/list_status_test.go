package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"reflect"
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

func (*changingListSource) ListChanges(context.Context, []string) ([]*SessionListRow, error) {
	return []*SessionListRow{{ID: "s", Status: "working"}}, nil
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

func (reads gatedListReads) ListChanges(ctx context.Context, ids []string) ([]*SessionListRow, error) {
	read := listRead{ctx, make(chan struct{})}
	reads <- read
	<-read.release
	return []*SessionListRow{{ID: ids[0]}}, nil
}

func localListSubscriber(t *testing.T, source SessionListSource) (*Server, *Client, func(int64)) {
	t.Helper()
	s := &Server{list: newListWatch(source)}
	t.Cleanup(s.Close)
	c := &Client{ctx: t.Context(), ready: true, stats: &s.wsStats}
	token := s.list.attach(c)
	return s, c, func(generation int64) {
		t.Helper()
		if _, err := s.list.subscription(t.Context(), c, generation, token, true); err != nil {
			t.Fatal(err)
		}
	}
}

func TestListShutdownJoinsBatchesAcrossResets(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		reads := make(gatedListReads)
		s, c, subscribe := localListSubscriber(t, reads)
		start := func(generation int64, id string) listRead {
			t.Helper()
			subscribe(generation)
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

type listChangesFunc func([]string) ([]*SessionListRow, error)

func (listChangesFunc) ListRows(context.Context) ([]SessionListRow, error) {
	return []SessionListRow{{ID: "gone"}}, nil
}

func (f listChangesFunc) ListChanges(_ context.Context, ids []string) ([]*SessionListRow, error) {
	return f(ids)
}

func TestListBatchesPreserveOrderAndArchiveOnlyChanges(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var calls [][]string
		s, c, subscribe := localListSubscriber(t, listChangesFunc(func(ids []string) ([]*SessionListRow, error) {
			calls = append(calls, ids)
			rows := make([]*SessionListRow, len(ids))
			for i, id := range ids {
				if id != "gone" && id != "unknown" {
					rows[i] = &SessionListRow{ID: id}
				}
			}
			return rows, nil
		}))
		subscribe(7)
		for _, id := range []string{"z", "gone", "a", "z", "unknown", "d", "e", "f", "g", "j", "i"} {
			s.SessionChanged(id)
		}
		s.ArchiveChanged()
		time.Sleep(2 * listCoalesce)
		synctest.Wait()
		s.ArchiveChanged()
		time.Sleep(2 * listCoalesce)
		synctest.Wait()
		want := [][]string{{"z", "gone", "a", "unknown", "d", "e", "f", "g"}, {"j", "i"}}
		if !reflect.DeepEqual(calls, want) || len(c.out) != 3 {
			t.Fatalf("source calls %v, frames %d", calls, len(c.out))
		}
		for i, upserts := range [][]string{{"z", "a", "d", "e", "f", "g"}, {"j", "i"}, {}} {
			var frame SessionListChanged
			if err := json.Unmarshal(c.out[i].frames[0], &frame); err != nil {
				t.Fatal(err)
			}
			rows := make([]SessionListRow, len(upserts))
			for j, id := range upserts {
				rows[j] = SessionListRow{ID: id, Status: "inactive", Tags: []string{}, TagMeta: map[string]TagMeta{}}
			}
			remove := []string{}
			if i == 0 {
				remove = []string{"gone"}
			}
			expected := SessionListChanged{"session_list_changed", 7, int64(i + 1), rows, remove, i != 1}
			if !reflect.DeepEqual(frame, expected) {
				t.Fatalf("frame %d: %+v, want %+v", i, frame, expected)
			}
		}
	})
}

func TestListFailedBatchResetsAndResubscribes(t *testing.T) {
	for _, tc := range []struct {
		name string
		rows []*SessionListRow
		err  error
	}{
		{"error", []*SessionListRow{{ID: "a"}, nil}, errors.New("read failed")},
		{"short", []*SessionListRow{{ID: "a"}}, nil},
		{"long", []*SessionListRow{{ID: "a"}, nil, nil}, nil},
		{"wrong id", []*SessionListRow{{ID: "a"}, {ID: "other"}}, nil},
	} {
		t.Run(tc.name, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				calls := 0
				s, c, subscribe := localListSubscriber(t, listChangesFunc(func(ids []string) ([]*SessionListRow, error) {
					calls++
					if calls == 1 {
						return tc.rows, tc.err
					}
					return []*SessionListRow{{ID: "new"}}, nil
				}))
				subscribe(1)
				s.SessionChanged("a")
				s.SessionChanged("gone")
				time.Sleep(2 * listCoalesce)
				synctest.Wait()
				var reset SessionListReset
				if len(c.out) != 1 || json.Unmarshal(c.out[0].frames[0], &reset) != nil || reset != (SessionListReset{"session_list_reset", 1, 1}) {
					t.Fatalf("expected only a reset, got %d frames, reset %+v", len(c.out), reset)
				}
				s.SessionChanged("ignored")
				subscribe(2)
				s.SessionChanged("new")
				time.Sleep(2 * listCoalesce)
				synctest.Wait()
				var change SessionListChanged
				if calls != 2 || len(c.out) != 2 || json.Unmarshal(c.out[1].frames[0], &change) != nil ||
					change.Generation != 2 || change.Seq != 1 || len(change.Upsert) != 1 || change.Upsert[0].ID != "new" {
					t.Fatalf("after resubscribe: %d calls, %d frames, change %+v", calls, len(c.out), change)
				}
			})
		})
	}
}
