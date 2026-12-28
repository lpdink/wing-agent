package session

import (
	"context"
	"testing"
	"time"
)

func TestCanceledConnectionCannotLeaveLateWatcher(t *testing.T) {
	ctx := testContext(t)
	owner := New(ctx, "target", nil, nil, nil)
	defer owner.Close(ctx)
	oldConn, disconnect := context.WithCancel(ctx)
	defer disconnect()
	prepared, resume := make(chan struct{}), make(chan struct{})
	attached := make(chan error, 1)
	accept := func(...Event) bool { return true }
	go func() {
		attached <- owner.attach(ctx, oldConn, "client", false, func(Snapshot) bool {
			close(prepared)
			<-resume
			return true
		}, accept)
	}()
	select {
	case <-prepared:
	case <-ctx.Done():
		close(resume)
		t.Fatal("attach did not reach snapshot enqueue")
	}
	disconnect()
	close(resume)
	if err := <-attached; err == nil {
		t.Fatal("reported an attachment for a client already disconnected during snapshot enqueue")
	}
	readCount := func() int {
		t.Helper()
		count, err := invoke(ctx, owner, func(st *state) (int, error) { return len(st.watchers), nil })
		if err != nil {
			t.Fatal(err)
		}
		return count
	}
	if got := readCount(); got != 0 {
		t.Fatalf("canceled subscribe left %d watchers", got)
	}

	first, cancelFirst := context.WithCancel(ctx)
	defer cancelFirst()
	replacement, cancelReplacement := context.WithCancel(ctx)
	defer cancelReplacement()
	for _, connection := range []context.Context{first, replacement} {
		if err := owner.attach(ctx, connection, "client", false, func(Snapshot) bool { return true }, accept); err != nil {
			t.Fatal(err)
		}
	}
	cancelFirst()
	if got := readCount(); got != 1 {
		t.Fatalf("one refreshed subscription expected, got %d", got)
	}
	cancelReplacement()
	for readCount() != 0 {
		if ctx.Err() != nil {
			t.Fatal("refreshed subscription stayed attached after its connection closed")
		}
		time.Sleep(time.Millisecond)
	}
}
