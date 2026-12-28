package fleet

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

func installSSHScript(t testing.TB, script string) string {
	t.Helper()
	root := t.TempDir()
	command := filepath.Join(root, "ssh")
	if err := os.WriteFile(command, []byte("#!/bin/sh\n"+script), 0o700); err != nil {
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

func TestSSHReportsLostControlDiagnostics(t *testing.T) {
	installSSHScript(t, `
if [ "$1" = -N ]; then
    : > "$5"
    exec sleep 10
fi
rm "$4" || exit 200
printf 'Broken pipe\n' >&2
exit 255
`)
	if _, err := openSSH(t.Context(), hostSpec{alias: "dev", port: 4321}, time.Second); err == nil || err.Error() != "Broken pipe" {
		t.Fatalf("missing forward diagnostics: %v", err)
	}
}

const noisySSHScript = `
if [ "$1" != -N ]; then exit 0; fi
emit() { dd if=/dev/zero bs=65536 count="$1" 3>&2 2>/dev/null >&3 3>&-; }
emit 16 || exit 200
: > "$5" || exit 201
IFS= read -r ready < "$FLEET_SSH_STDERR_GATE" || exit 202
for round in 1 2 3 4; do
    emit 64 || exit 203
done
`

func noisySSHGate(t testing.TB) *os.File {
	t.Helper()
	status := installSSHScript(t, noisySSHScript)
	path := filepath.Join(filepath.Dir(status), "stderr-gate")
	if err := syscall.Mkfifo(path, 0o600); err != nil {
		t.Fatal(err)
	}
	gate, err := os.OpenFile(path, os.O_RDWR|syscall.O_NONBLOCK, 0)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = gate.Close() })
	t.Setenv("FLEET_SSH_STDERR_GATE", path)
	return gate
}

func runNoisySSH(t testing.TB, gate *os.File) (atHandoff, afterDrain int) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	link, err := openSSH(ctx, hostSpec{alias: "dev", port: 4321}, 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := link.close(); err != nil {
			t.Error(err)
		}
	}()
	master := link.(*sshTunnel).master
	master.stderr.mu.Lock()
	atHandoff = master.stderr.buffer.Cap()
	master.stderr.mu.Unlock()
	if _, err := gate.WriteString("connected\n"); err != nil {
		t.Fatal(err)
	}
	select {
	case <-link.done():
		if master.err != nil {
			t.Fatalf("noisy SSH exited before writing all stderr: %v", master.err)
		}
	case <-ctx.Done():
		t.Fatal("noisy SSH did not finish writing stderr")
	}
	return atHandoff, master.stderr.buffer.Cap()
}

func TestSSHDrainsStderrAfterHandoff(t *testing.T) {
	atHandoff, afterDrain := runNoisySSH(t, noisySSHGate(t))
	if atHandoff != 0 || afterDrain != 0 {
		t.Fatalf("SSH retained stderr capacity: %d bytes at handoff, %d after drain", atHandoff, afterDrain)
	}
}

func BenchmarkSSHStderrAfterHandoff(b *testing.B) {
	gate := noisySSHGate(b)
	b.ReportAllocs()
	b.SetBytes(17 << 20)
	var retained int
	for b.Loop() {
		_, afterDrain := runNoisySSH(b, gate)
		retained += afterDrain
	}
	b.ReportMetric(float64(retained)/float64(b.N), "retained-B/op")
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

func TestSSHForwardExhaustionRetiresMaster(t *testing.T) {
	status := installSSHScript(t, `
if [ "$1" = -N ]; then
    printf '%s\n%s\n' "$5" "$*" > "$FLEET_SSH_CONTROL_PATH"
    : > "$5"
    exec sleep 60
fi
printf '%s\n' "$8" >> "$FLEET_SSH_CONTROL_PATH"
exit 1
`)
	host := hostSpec{alias: "dev", port: 4321, override: HostConfig{Hostname: "moved.example", User: "builder"}}
	link, err := openSSH(t.Context(), host, 3*time.Second)
	if link != nil {
		_ = link.close()
		t.Fatal("forward succeeded despite repeated bind failures")
	}
	if err == nil || !strings.Contains(err.Error(), "could not bind") {
		t.Fatalf("forward error = %v", err)
	}
	events, err := os.ReadFile(status)
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(strings.TrimSpace(string(events)), "\n")
	if len(lines) != 5 || !strings.Contains(lines[1], "-o HostName=moved.example -l builder -- dev") {
		t.Fatalf("expected one overridden master and three forward attempts: %s", events)
	}
	if _, err := os.Stat(filepath.Dir(lines[0])); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("failed forward leaked its control directory: %v", err)
	}
}

func TestSSHStartupFailureAndCancellation(t *testing.T) {
	host := hostSpec{alias: "dev", port: 4321}
	t.Setenv("PATH", t.TempDir())
	if _, err := openSSH(t.Context(), host, time.Second); !errors.Is(err, exec.ErrNotFound) {
		t.Fatalf("missing SSH executable: %v", err)
	}
	status := installSSHScript(t, `: > "$FLEET_SSH_CONTROL_PATH"; exit 23`)
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, err := openSSH(ctx, host, time.Second); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled open: %v", err)
	}
	if _, err := os.Stat(status); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("cancelled request started SSH: %v", err)
	}
	if _, err := openSSH(t.Context(), host, time.Second); err == nil || !strings.Contains(err.Error(), "exited with code 23") {
		t.Fatalf("silent exit lost the status code: %v", err)
	}
}
