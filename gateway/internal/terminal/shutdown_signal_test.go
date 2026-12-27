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
	fifo := filepath.Join(home, "input")
	if err := unix.Mkfifo(fifo, 0o600); err != nil {
		t.Fatal(err)
	}
	// Holding both ends lets cleanup queue a line even before the shell opens its reader.
	input, err := os.OpenFile(fifo, os.O_RDWR|unix.O_NONBLOCK, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer input.Close()
	script := `#!/bin/sh
exec 3<input
trap '' HUP
printf 'ready\n'
read -r line <&3
exit 42
`
	if err := os.WriteFile(shell, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	s := New(nil)
	info, err := s.Create(CreateOptions{Shell: &shell, Cols: 80, Rows: 24})
	if err != nil {
		t.Fatal(err)
	}
	term := s.Get(info.ID)
	defer func() {
		select {
		case <-term.pumped:
			return
		default:
		}
		if _, err := input.WriteString("\n"); err != nil {
			t.Errorf("release shell: %v", err)
		}
		select {
		case <-term.pumped:
		case <-time.After(5 * time.Second):
			t.Error("shell did not exit after FIFO release")
		}
	}()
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
	stopped := make(chan struct{})
	go func() {
		s.Shutdown()
		close(stopped)
	}()
	select {
	case <-stopped:
	case <-time.After(5 * time.Second):
		t.Fatal("shutdown did not terminate the shell")
	}
	select {
	case <-term.pumped:
	default:
		t.Fatal("shutdown returned before final PTY read")
	}
	state := term.snapshot()
	if state.Alive || state.Exit == nil || state.Exit.Code != nil ||
		state.Exit.Signal == nil || *state.Exit.Signal != int(unix.SIGTERM) {
		t.Fatalf("expected SIGTERM exit after ignored hangup: %+v", state.Exit)
	}
}
