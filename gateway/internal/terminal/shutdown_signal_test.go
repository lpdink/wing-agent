package terminal

import (
	"bytes"
	"os"
	"path/filepath"
	"testing"
	"time"

	"golang.org/x/sys/unix"
)

func TestShutdownWaitsForShellIgnoringHangup(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	shell := filepath.Join(home, "reader")
	// A FIFO keeps the shell blocked even after its PTY reaches EOF.
	if err := unix.Mkfifo(filepath.Join(home, "input"), 0o600); err != nil {
		t.Fatal(err)
	}
	script := "#!/bin/sh\ntrap '' HUP\nprintf 'ready\\n'\nread -r line <input\n"
	if err := os.WriteFile(shell, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	s := New(nil)
	t.Cleanup(s.Shutdown)
	info, err := s.Create(CreateOptions{Shell: &shell, Cols: 80, Rows: 24})
	if err != nil {
		t.Fatal(err)
	}
	term := s.Get(info.ID)
	viewer, _, replay, err := term.Attach(80, 24)
	if err != nil {
		t.Fatal(err)
	}
	output := bytes.NewBuffer(replay)
	deadline := time.After(5 * time.Second)
	for !bytes.Contains(output.Bytes(), []byte("ready")) {
		select {
		case <-viewer.OutputReady():
			var buf [64]byte
			n, exit := viewer.ReadOutput(buf[:])
			if exit != nil {
				t.Fatalf("early shell exit: %+v", exit)
			}
			output.Write(buf[:n])
		case <-deadline:
			t.Fatalf("shell did not become ready: %q", output.Bytes())
		}
	}
	s.Shutdown()
	state := term.snapshot()
	if state.Alive || state.Exit == nil || state.Exit.Code != nil ||
		state.Exit.Signal == nil || *state.Exit.Signal != int(unix.SIGTERM) {
		t.Fatalf("expected SIGTERM exit after ignored hangup: %+v", state.Exit)
	}
	select {
	case <-term.pumped:
	default:
		t.Fatal("shutdown returned before final PTY read")
	}
}
