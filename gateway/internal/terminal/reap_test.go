package terminal

import (
	"errors"
	"testing"
	"time"
)

func TestReapChecksAttachmentAtClose(t *testing.T) {
	now := time.Now()
	term := &Terminal{info: Info{Alive: true}, detachedAt: now.Add(-IdleTTL + time.Second)}
	if reason, closed := term.beginClose(now); closed {
		t.Fatalf("terminal expired early: %s", reason)
	}
	term.info.Alive = false
	viewer, _, _, err := term.Attach(80, 24)
	if err != nil {
		t.Fatal(err)
	}
	if reason, closed := term.beginClose(now); closed {
		t.Fatalf("reap closed the attached, exited terminal: %s", reason)
	}
	viewer.Detach()
	if reason, closed := term.beginClose(now); !closed || reason != "exited" {
		t.Fatalf("unwatched exited terminal: %q, closed=%v", reason, closed)
	}
	if _, _, _, err := term.Attach(80, 24); !errors.Is(err, ErrMissing) {
		t.Fatalf("attach after reap: %v", err)
	}
	idle := &Terminal{info: Info{Alive: true}, detachedAt: now.Add(-IdleTTL)}
	if reason, closed := idle.beginClose(now); !closed || reason != "idle" {
		t.Fatalf("expired terminal: %q, closed=%v", reason, closed)
	}
}
