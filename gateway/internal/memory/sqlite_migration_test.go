package memory

import (
	"context"
	"database/sql"
	"errors"
	"testing"
	"time"
)

func TestSchemaRebuildIgnoresCallerDeadlineAndKeepsPool(t *testing.T) {
	ctx := t.Context()
	s := newTestStore(t)
	if _, err := s.Create(ctx, "policy", "--original", nil); err != nil {
		t.Fatal(err)
	}
	if err := s.Close(); err != nil {
		t.Fatal(err)
	}
	locker, err := sql.Open("sqlite", s.path)
	if err != nil {
		t.Fatal(err)
	}
	defer locker.Close()
	locker.SetMaxOpenConns(1)
	if _, err := locker.ExecContext(ctx, "PRAGMA user_version=0"); err != nil {
		t.Fatal(err)
	}
	if _, err := locker.ExecContext(ctx, "BEGIN IMMEDIATE"); err != nil {
		t.Fatal(err)
	}
	reopened := New(s.path, nil)
	defer func() {
		if err := reopened.Close(); err != nil {
			t.Error(err)
		}
	}()
	short, cancel := context.WithTimeout(ctx, time.Second)
	defer cancel()
	type result struct {
		pools *connections
		err   error
	}
	done := make(chan result, 1)
	go func() {
		pools, err := reopened.connect(short)
		done <- result{pools, err}
	}()
	time.Sleep(2 * time.Second)
	if _, err := locker.ExecContext(ctx, "ROLLBACK"); err != nil {
		t.Fatal(err)
	}
	got := <-done
	if got.err != nil || got.pools == nil {
		t.Fatalf("connect after caller deadline: %v", got.err)
	}
	if p := memoryPage(t, reopened, Browse{Text: new("--original")}); len(p.Items) != 1 {
		t.Fatalf("rebuilt index: %+v", p)
	}
	var version int
	if err := got.pools.reader.QueryRowContext(ctx, "PRAGMA user_version").Scan(&version); err != nil || version != indexVersion() {
		t.Fatalf("user_version=%d want %d, err=%v", version, indexVersion(), err)
	}
}

func TestCloseDoesNotWaitForOpeningLock(t *testing.T) {
	s := newTestStore(t)
	if _, err := s.Create(t.Context(), "policy", "body", nil); err != nil {
		t.Fatal(err)
	}
	s.opening.Lock()
	done := make(chan error, 1)
	go func() { done <- s.Close() }()
	select {
	case err := <-done:
		if err != nil {
			t.Error(err)
		}
	case <-time.After(2 * time.Second):
		s.opening.Unlock()
		t.Fatal("Close waited for the opening lock")
	}
	s.opening.Unlock()
	if _, err := s.Browse(t.Context(), Browse{}); !errors.Is(err, errUnavailable) {
		t.Fatalf("after close: %v", err)
	}
}
