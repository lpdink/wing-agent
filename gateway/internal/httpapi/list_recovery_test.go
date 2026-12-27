package httpapi

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http/httptest"
	"strings"
	"testing"
	"testing/synctest"
	"time"
)

type retryListSource struct{ changingListSource }

func (s *retryListSource) ListRows(ctx context.Context) ([]SessionListRow, error) {
	if s.scans.CompareAndSwap(1, 2) {
		return nil, &Error{Status: 503, Detail: "snapshot unavailable"}
	}
	return s.changingListSource.ListRows(ctx)
}

func TestListUnsubscribeCancelsSnapshotAndRetryRestoresStream(t *testing.T) {
	source := &retryListSource{changingListSource{started: make(chan struct{}), finish: make(chan struct{})}}
	s, server := testServer(t, Options{SessionList: source})
	socket := dial(t, server.URL+"/ws", nil)
	var hello ConnectResponse
	readWS(t, socket, &hello)
	const path = "/api/session/list/"
	request := func(gen int) string { return fmt.Sprintf(`{"generation":%d,"token":%q}`, gen, hello.SessionListToken) }
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	r := httptest.NewRequestWithContext(ctx, "POST", path+"subscribe", strings.NewReader(request(1)))
	r.Header.Set("Content-Type", "application/json")
	r.Header.Set("X-Client-Id", hello.ClientID)
	result := httptest.NewRecorder()
	done := make(chan struct{})
	go func() {
		defer close(done)
		s.ServeHTTP(result, r)
	}()
	select {
	case <-source.started:
	case <-ctx.Done():
		t.Fatal("scan did not start")
	}
	if status, body := post(t, server.URL+path+"unsubscribe", hello.ClientID, request(1)); status != 200 {
		t.Fatalf("cancel: %d %s", status, body)
	}
	select {
	case <-done:
		if result.Code != 409 || !strings.Contains(result.Body.String(), "invalidated") {
			t.Fatalf("canceled scan: %d %s", result.Code, result.Body)
		}
	case <-ctx.Done():
		t.Fatal("unsubscribe did not interrupt scan")
	}
	close(source.finish)
	subscribe := server.URL + path + "subscribe"
	if status, body := post(t, subscribe, hello.ClientID, request(0)); status != 422 {
		t.Fatalf("zero generation accepted after cancellation: %d %s", status, body)
	}
	if status, body := post(t, subscribe, hello.ClientID, request(1)); status != 409 {
		t.Fatalf("reused canceled generation: %d %s", status, body)
	}
	if status, body := post(t, subscribe, hello.ClientID, request(2)); status != 503 ||
		!strings.Contains(body, "snapshot unavailable") {
		t.Fatalf("scan failure: %d %s", status, body)
	}
	status, body := post(t, subscribe, hello.ClientID, request(2))
	var snapshot SessionListSnapshot
	if status != 200 || json.Unmarshal([]byte(body), &snapshot) != nil || snapshot.Generation != 2 ||
		snapshot.Seq != 0 || len(snapshot.Sessions) != 1 || snapshot.Sessions[0].ID != "s" {
		t.Fatalf("retry: %d %s", status, body)
	}
	s.SessionChanged("s")
	var change SessionListChanged
	readWS(t, socket, &change)
	if change.Type != "session_list_changed" || change.Generation != 2 || change.Seq != 1 ||
		len(change.Upsert) != 1 || change.Upsert[0].Status != "working" {
		t.Fatalf("retry delta: %+v", change)
	}
	detached := s.Client(hello.ClientID).Detached()
	socket.Close()
	select {
	case <-detached:
	case <-ctx.Done():
		t.Fatal("watch did not detach")
	}
	if status, body := post(t, subscribe, hello.ClientID, request(3)); status != 400 ||
		!strings.Contains(body, "not connected") {
		t.Fatalf("late refresh after disconnect: %d %s", status, body)
	}
}

func TestListSplitPreservesRemovalAndResetsOnUnsplittableRow(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		name := strings.Repeat("a", SoftFrameBytes/2)
		s, c, subscribe := localListSubscriber(t, listChangesFunc(func(ids []string) ([]*SessionListRow, error) {
			rows := make([]*SessionListRow, len(ids))
			for i, id := range ids {
				if id != "gone" {
					rows[i] = &SessionListRow{ID: id, Name: new(name)}
				}
			}
			return rows, nil
		}))
		// An unbuffered wake prevents two split frames from waking two separate batches.
		c.wake = make(chan struct{})
		waitBatch := func() {
			t.Helper()
			select {
			case <-c.wake:
				synctest.Wait()
			case <-time.After(time.Second):
				t.Fatal("no list update")
			}
		}
		subscribe(5)
		s.SessionChanged("first")
		s.SessionChanged("second")
		s.SessionChanged("gone")
		s.ArchiveChanged()
		waitBatch()
		if len(c.out) != 2 {
			t.Fatalf("got %d batches, want two deltas", len(c.out))
		}
		for i, id := range []string{"first", "second"} {
			var delta SessionListChanged
			frame := c.out[i].frames[0]
			if len(frame) > SoftFrameBytes || json.Unmarshal(frame, &delta) != nil ||
				delta.Type != "session_list_changed" || delta.Generation != 5 || delta.Seq != int64(i+1) ||
				len(delta.Upsert) != 1 || delta.Upsert[0].ID != id || delta.Upsert[0].Name == nil || *delta.Upsert[0].Name != name {
				t.Fatalf("split %d: %d bytes, generation %d seq %d", i, len(frame), delta.Generation, delta.Seq)
			}
			if delta.ArchiveChanged != (i == 1) || len(delta.Remove) != i || (i == 1 && delta.Remove[0] != "gone") {
				t.Fatalf("split %d archive=%t remove=%v", i, delta.ArchiveChanged, delta.Remove)
			}
		}
		name += name
		s.SessionChanged("first")
		waitBatch()
		var reset SessionListReset
		if len(c.out) != 3 || json.Unmarshal(c.out[2].frames[0], &reset) != nil ||
			reset != (SessionListReset{"session_list_reset", 5, 3}) {
			t.Fatalf("expected reset after split, got %d frames, reset %+v", len(c.out), reset)
		}
		subscribe(6)
		name = "restored"
		s.SessionChanged("first")
		waitBatch()
		var delta SessionListChanged
		if len(c.out) != 4 || json.Unmarshal(c.out[3].frames[0], &delta) != nil || delta.Generation != 6 ||
			delta.Seq != 1 || len(delta.Upsert) != 1 || delta.Upsert[0].Name == nil || *delta.Upsert[0].Name != name {
			t.Fatal("missing fresh delta after reset")
		}
	})
}
