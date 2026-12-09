package process

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestRunCapturesExitAndStreams(t *testing.T) {
	result, err := Run(t.Context(), Command{Path: "/bin/sh", Args: []string{"-c", "printf out; printf err >&2; exit 7"}, Timeout: time.Second})
	if err != nil || result.ExitCode != 7 || string(result.Stdout) != "out" || string(result.Stderr) != "err" {
		t.Fatalf("Run = %+v, %v", result, err)
	}
}

func TestRunTimeoutKeepsPartialOutput(t *testing.T) {
	result, err := Run(t.Context(), Command{Path: "/bin/sh", Args: []string{"-c", "printf out; printf err >&2; sleep 10"}, Timeout: 150 * time.Millisecond})
	if !errors.Is(err, ErrTimeout) || string(result.Stdout) != "out" || string(result.Stderr) != "err" {
		t.Fatalf("Run = %+v, %v", result, err)
	}
}

func TestRunCancellationKillsGroupAfterShellExit(t *testing.T) {
	cwd := t.TempDir()
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	exited := make(chan error, 1)
	measured := make(chan struct{})
	go func() {
		_, err := Run(ctx, Command{Path: "/bin/sh", Dir: cwd, Args: []string{"-c", "(sleep 1; touch late) & exit 0"}, Timeout: 3 * time.Second,
			Measure: func(time.Duration) func() { return func() { close(measured) } },
		})
		exited <- err
	}()
	select {
	case <-measured:
	case <-time.After(3 * time.Second):
		t.Fatal("shell exit was not observed while descendant held pipe")
	}
	cancel()
	select {
	case err := <-exited:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("Run error = %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("cancel did not unblock Run")
	}
	time.Sleep(1100 * time.Millisecond)
	if _, err := os.Stat(filepath.Join(cwd, "late")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("late side effect: %v", err)
	}
}
