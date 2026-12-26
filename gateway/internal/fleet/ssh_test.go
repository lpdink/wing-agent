package fleet

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

func installSSHScript(t *testing.T, script string) string {
	t.Helper()
	root := t.TempDir()
	command := filepath.Join(root, "ssh")
	writeTestFile(t, command, "#!/bin/sh\n"+script)
	if err := os.Chmod(command, 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", root+string(os.PathListSeparator)+os.Getenv("PATH"))
	statusFile := filepath.Join(root, "control-path")
	t.Setenv("FLEET_SSH_CONTROL_PATH", statusFile)
	return statusFile
}

func TestSSHForwardRetriesUntilBindSucceeds(t *testing.T) {
	status := installSSHScript(t, `
if [ "$1" = -N ]; then
    [ "$LC_ALL" = C ] && [ "$SSH_ASKPASS_REQUIRE" = never ] || exit 200
    printf '%s' "$5" > "$FLEET_SSH_CONTROL_PATH"
    : > "$5"
    while :; do sleep 10; done
fi
[ "$1" = -F ] && [ "$2" = /dev/null ] && [ "$6" = forward ] || exit 201
printf '%s\n' "$8" >> "$4.attempts"
[ "$(wc -l < "$4.attempts")" -ge 3 ]
`)
	link, err := openSSH(t.Context(), hostSpec{alias: "dev", port: 4321}, 3*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if link != nil {
			_ = link.close()
		}
	}()
	control, err := os.ReadFile(status)
	if err != nil {
		t.Fatal(err)
	}
	attempts, err := os.ReadFile(string(control) + ".attempts")
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Fields(string(attempts))
	if len(lines) != 3 || lines[2] != link.address()+":"+loopback+":4321" {
		t.Fatalf("forwards %v, address %s", lines, link.address())
	}
	if err := link.close(); err != nil {
		t.Fatal(err)
	}
	<-link.done()
	link = nil
	if _, err := os.Stat(filepath.Dir(string(control))); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("private SSH directory was not removed: %v", err)
	}
}

func TestSSHAbortsForwardAndMasterOnTimeout(t *testing.T) {
	status := installSSHScript(t, `
if [ "$1" = -N ]; then
    printf '%s' "$5" > "$FLEET_SSH_CONTROL_PATH"
    : > "$5"
fi
while :; do sleep 10; done
`)
	link, err := openSSH(t.Context(), hostSpec{alias: "dev", port: 4321}, 300*time.Millisecond)
	if link != nil || !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("link = %v, err = %v", link, err)
	}
	control, err := os.ReadFile(status)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Dir(string(control))); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("private SSH directory was not removed: %v", err)
	}
}

func TestSSHReportsEarlyExitDiagnostics(t *testing.T) {
	installSSHScript(t, "printf 'Permission denied\\n' >&2\nexit 255\n")
	if _, err := openSSH(t.Context(), hostSpec{alias: "dev", port: 4321}, time.Second); err == nil || err.Error() != "Permission denied" {
		t.Fatalf("missing SSH diagnostics: %v", err)
	}
}

func TestSSHReapsProcessThatIgnoresTERM(t *testing.T) {
	status := installSSHScript(t, `
trap '' TERM
: > "$FLEET_SSH_CONTROL_PATH"
while :; do sleep 10; done
`)
	process, err := startSSH(t.Context(), "--", "dev")
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		select {
		case <-process.done:
		default:
			_ = process.terminate()
		}
	}()
	ctx, cancel := context.WithTimeout(t.Context(), 2*time.Second)
	defer cancel()
	for {
		if _, err := os.Stat(status); err == nil {
			break
		}
		select {
		case <-ctx.Done():
			t.Fatal("fake SSH process did not install its signal handler")
		case <-process.done:
			t.Fatal("fake SSH process exited early")
		case <-time.After(5 * time.Millisecond):
		}
	}
	if err := process.terminate(); err != nil {
		t.Fatal(err)
	}
	if status := process.command.ProcessState.Sys().(syscall.WaitStatus); status.Signal() != syscall.SIGKILL {
		t.Fatalf("expected SIGKILL, got %s", status.Signal())
	}
}
