package process

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"syscall"
	"testing"
	"time"
)

func TestRunReportsSpillFailureAndRecovers(t *testing.T) {
	root := t.TempDir()
	payload := make([]byte, captureMemoryLimit+1)
	for i := range payload {
		payload[i] = byte(i % 251)
	}
	path := filepath.Join(root, "input")
	if err := os.WriteFile(path, payload, 0o600); err != nil {
		t.Fatal(err)
	}
	cmd := Command{Path: "/bin/sh", Args: []string{"-c", "printf ready; cat input >&2"}, Dir: root, TempDir: path, Timeout: 5 * time.Second}
	result, err := Run(t.Context(), cmd)
	var pathErr *os.PathError
	if !errors.As(err, &pathErr) || pathErr.Path != path {
		t.Fatalf("spill failure = %v", err)
	}
	n := len(result.Stderr)
	if string(result.Stdout) != "ready" || n == 0 || n >= len(payload) || !bytes.Equal(result.Stderr, payload[:n]) {
		t.Fatalf("expected a nonempty partial prefix: stdout=%q stderr length=%d", result.Stdout, n)
	}
	cmd.TempDir = filepath.Join(root, "scratch")
	result, err = Run(t.Context(), cmd)
	if err != nil || result.ExitCode != 0 || string(result.Stdout) != "ready" || !bytes.Equal(result.Stderr, payload) {
		t.Fatalf("retry: exit=%d stdout=%q stderr length=%d err=%v", result.ExitCode, result.Stdout, len(result.Stderr), err)
	}
	if files, err := os.ReadDir(cmd.TempDir); err != nil || len(files) != 0 {
		t.Fatalf("scratch after retry: %v, %v", files, err)
	}
}

func TestRunCanceledBeforeSpawnHasNoSideEffects(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	cmd := Command{Path: "/bin/sh", Args: []string{"-c", "echo started > marker"}, Dir: t.TempDir(), Timeout: time.Second,
		Measure: func(time.Duration) func() { t.Fatal("started measurement"); return nil },
	}
	if _, err := Run(ctx, cmd); !errors.Is(err, context.Canceled) {
		t.Fatalf("Run = %v", err)
	}
	if _, err := os.Stat(filepath.Join(cmd.Dir, "marker")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("marker: %v", err)
	}
}

func TestRunCutsOffPipesStillHeldAfterExit(t *testing.T) {
	const child = "WING_TEST_HOLD_PIPES"
	address := &net.UnixAddr{Net: "unixgram", Name: "held.sock"}
	if os.Getenv(child) == "1" {
		conn, err := net.ListenUnixgram("unixgram", &net.UnixAddr{Net: "unixgram", Name: "sender.sock"})
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Close()
		// Queued SCM_RIGHTS keeps the pipe writers open past group exit on Linux.
		// This descriptor lifetime has not been verified on Darwin.
		if _, _, err := conn.WriteMsgUnix([]byte("hold"), syscall.UnixRights(1, 2), address); err != nil {
			t.Fatal(err)
		}
		fmt.Fprint(os.Stdout, "stdout before exit")
		fmt.Fprint(os.Stderr, "stderr before exit")
		return
	}
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	t.Chdir(t.TempDir())
	queue, err := net.ListenUnixgram("unixgram", address)
	if err != nil {
		t.Fatal(err)
	}
	defer queue.Close()
	guard := time.AfterFunc(10*time.Second, func() { queue.Close() })
	defer guard.Stop()
	result, err := Run(t.Context(), Command{
		Path: executable, Args: []string{"-test.run=^TestRunCutsOffPipesStillHeldAfterExit$"},
		Env: append(os.Environ(), child+"=1"), Timeout: 5 * time.Second,
	})
	if err != nil || result.ExitCode != 0 || !result.StdoutCut || !result.StderrCut ||
		!bytes.Contains(result.Stdout, []byte("stdout before exit")) || !bytes.Contains(result.Stderr, []byte("stderr before exit")) {
		t.Fatalf("exit=%d cut=%t/%t stdout=%q stderr=%q err=%v", result.ExitCode, result.StdoutCut, result.StderrCut, result.Stdout, result.Stderr, err)
	}
}
