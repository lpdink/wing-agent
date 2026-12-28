package terminal

import (
	"bytes"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestReplacementOwnsPTYUntilExitAndReap(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("WING_SESSION_ID", "parent")
	t.Chdir(home)
	t.Setenv("SHELL", filepath.Join(home, "reader"))
	script := `#!/bin/sh
read -r line
printf 'received=%s/%s/%s/%s\n' "$line" "$WING_SESSION_ID" "$TERM" "$COLORTERM"
exit 17
`
	var reaped []string
	service := New(func(id, reason string) { reaped = append(reaped, id+":"+reason) })
	t.Cleanup(service.Shutdown)
	sid := "child"
	options := CreateOptions{Cols: 80, Rows: 24, SessionID: &sid, CWD: new("./project")}
	if _, err := service.Create(options); err == nil ||
		!strings.Contains(err.Error(), "not a directory") {
		t.Fatalf("missing working directory: %v", err)
	}
	if err := os.Mkdir("project", 0o700); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Create(options); !errors.Is(err, os.ErrNotExist) || len(service.List()) != 0 {
		t.Fatalf("failed spawn left terminals %v, err=%v", service.List(), err)
	}
	if err := os.WriteFile(os.Getenv("SHELL"), []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	info, err := service.Create(options)
	if err != nil {
		t.Fatal(err)
	}
	term := service.Get(info.ID)
	old, _, _, err := term.Attach(80, 24)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, _, err := term.Attach(0, 24); !errors.Is(err, os.ErrInvalid) {
		t.Fatalf("invalid attach: %v", err)
	}
	current, attach, _, err := term.Attach(100, 30)
	if err != nil || attach.PID != info.PID || attach.Cols != 100 || attach.Rows != 30 {
		t.Fatalf("replacement: %+v, %v", attach, err)
	}
	select {
	case <-old.Done():
		if code, reason := old.CloseStatus(); code != 4009 || reason != "superseded" {
			t.Fatalf("old viewer closed %d %q", code, reason)
		}
	default:
		t.Fatal("replaced viewer still open")
	}
	current.Resize(110, 32)
	current.Redraw()
	old.Resize(60, 20)
	old.Input(strings.NewReader("stale\n"))
	old.Detach()
	service.Reap(time.Now().Add(IdleTTL))
	if list := service.List(); len(list) != 1 || list[0].Cols != 110 || list[0].Rows != 32 ||
		list[0].CWD != filepath.Join(home, "project") || !list[0].Alive {
		t.Fatalf("after stale viewer operations: %+v", list)
	}
	current.Input(strings.NewReader("fresh\n"))
	var output bytes.Buffer
	buf := make([]byte, OutputFrameBytes)
	timeout := time.After(5 * time.Second)
	for {
		select {
		case <-current.OutputReady():
			n, status := current.ReadOutput(buf)
			output.Write(buf[:n])
			if status == nil {
				continue
			}
			if status.Code == nil || *status.Code != 17 || status.Signal != nil ||
				!strings.Contains(output.String(), "received=fresh/child/xterm-256color/truecolor") ||
				strings.Contains(output.String(), "stale") {
				t.Fatalf("exit=%+v output=%q", status, output.String())
			}
		case <-timeout:
			t.Fatalf("waiting for exit after %q", output.String())
		}
		break
	}
	current.Detach()
	late, _, history, err := term.Attach(80, 24)
	if err != nil || string(history) != resetScreen+output.String() {
		t.Fatalf("exit replay: %q, %v", history, err)
	}
	awaitTerminalOutput(t, late)
	if n, status := late.ReadOutput(buf); n != 0 || status == nil || status.Code == nil || *status.Code != 17 {
		t.Fatalf("exit after replay: %d bytes, %+v", n, status)
	}
	late.Detach()
	service.Reap(time.Now())
	if len(reaped) != 1 || reaped[0] != info.ID+":exited" || service.Get(info.ID) != nil || service.Close(info.ID) {
		t.Fatalf("exit not reaped once: %v", reaped)
	}
}

func TestViewerOverflowRetainsCompleteLinesForReattach(t *testing.T) {
	term := &Terminal{pumped: make(chan struct{})}
	slow, _, _, err := term.Attach(80, 24)
	if err != nil {
		t.Fatal(err)
	}
	term.appendOutput([]byte("old\n"))
	term.appendOutput(bytes.Repeat([]byte{'x'}, viewerOutputBytes-4))
	select {
	case <-slow.Done():
		t.Fatal("viewer closed at budget")
	default:
	}
	term.appendOutput([]byte("\nlast line\n"))
	select {
	case <-slow.Done():
		if code, reason := slow.CloseStatus(); code != 1013 || reason != "slow consumer" {
			t.Fatalf("overflow closed %d %q", code, reason)
		}
	default:
		t.Fatal("viewer remained after overflow")
	}
	next, attached, replay, err := term.Attach(80, 24)
	if err != nil || !attached.Replayed || string(replay) != resetScreen+truncated+"last line\n" {
		t.Fatalf("replay after overflow: %d bytes, %+v, %v", len(replay), attached, err)
	}
	term.appendOutput([]byte("live"))
	buf := make([]byte, 16)
	if n, exit := slow.ReadOutput(buf); n != 0 || exit != nil {
		t.Fatal("detached viewer consumed new output")
	}
	awaitTerminalOutput(t, next)
	if n, exit := next.ReadOutput(buf); string(buf[:n]) != "live" || exit != nil {
		t.Fatalf("new viewer: %q, %+v", buf[:n], exit)
	}
}

func TestFullServiceReclaimsOnlyExitedDetachedShellAndJoinsShutdown(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	shell := filepath.Join(home, "reader")
	if err := os.WriteFile(shell, []byte("#!/bin/sh\nread -r line\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	var reaped []string
	s := New(func(id, reason string) { reaped = append(reaped, id+":"+reason) })
	t.Cleanup(s.Shutdown)
	options := CreateOptions{Shell: &shell, Cols: 80, Rows: 24}
	var shells []*Terminal
	for range MaxTerminals {
		info, err := s.Create(options)
		if err != nil {
			t.Fatal(err)
		}
		shells = append(shells, s.Get(info.ID))
	}
	first := shells[0]
	viewer, attached, _, err := first.Attach(80, 24)
	if err != nil {
		t.Fatal(err)
	}
	viewer.Input(strings.NewReader("finish\n"))
	select {
	case <-first.pumped:
	case <-time.After(5 * time.Second):
		t.Fatal("shell did not exit")
	}
	if _, err := s.Create(options); !errors.Is(err, ErrLimit) || len(reaped) != 0 {
		t.Fatalf("replaced watched shell: err=%v reaped=%v", err, reaped)
	}
	viewer.Detach()
	replacement, err := s.Create(options)
	if err != nil || len(reaped) != 1 || reaped[0] != attached.ID+":exited" || s.Get(attached.ID) != nil ||
		len(s.List()) != MaxTerminals {
		t.Fatalf("automatic reap: err=%v reaped=%v", err, reaped)
	}
	last := s.Get(replacement.ID)
	active, _, _, err := last.Attach(80, 24)
	if err != nil {
		t.Fatal(err)
	}
	other := shells[1].snapshot().ID
	if !s.Close(other) || s.Get(other) != nil || s.Get(replacement.ID) != last {
		t.Fatal("closing a peer did not preserve the replacement")
	}
	select {
	case <-active.Done():
		t.Fatal("closing a peer detached the active viewer")
	default:
	}
	s.Shutdown()
	select {
	case <-active.Done():
		if code, reason := active.CloseStatus(); code != 1000 || reason != "terminal closed" {
			t.Fatalf("shutdown close %d %q", code, reason)
		}
	default:
		t.Fatal("shutdown left viewer attached")
	}
	for _, term := range append(shells, last) {
		select {
		case <-term.pumped:
			if status := term.snapshot(); status.Alive || status.Exit == nil {
				t.Fatalf("missing exit after shutdown: %+v", status)
			}
		default:
			t.Fatal("shutdown returned before PTY output completed")
		}
	}
	if _, err := s.Create(options); !errors.Is(err, ErrLimit) || len(s.List()) != 0 || len(reaped) != 1 {
		t.Fatalf("post-shutdown create: err=%v terminals=%v reaped=%v", err, s.List(), reaped)
	}
}
