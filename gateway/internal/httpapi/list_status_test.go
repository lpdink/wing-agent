package httpapi

import (
	"context"
	"fmt"
	"sync/atomic"
	"testing"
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
