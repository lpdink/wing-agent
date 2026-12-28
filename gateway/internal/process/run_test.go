package process

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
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

func TestRunSpillsAndKeepsCompleteOutputOnTimeout(t *testing.T) {
	root := t.TempDir()
	const textSize = 512 * 1024
	command := `i=0; while [ "$i" -lt 512 ]; do printf '%01024d' 0; i=$((i+1)); done; printf partial >&2; sleep 10`
	result, err := Run(t.Context(), Command{Path: "/bin/sh", Args: []string{"-c", command}, Timeout: 500 * time.Millisecond, TempDir: root})
	if !errors.Is(err, ErrTimeout) || len(result.Stdout) != textSize || cap(result.Stdout) != textSize || string(result.Stderr) != "partial" {
		t.Fatalf("size=%d cap=%d stderr=%q err=%v", len(result.Stdout), cap(result.Stdout), result.Stderr, err)
	}
	if entries, err := os.ReadDir(root); err != nil || len(entries) != 0 {
		t.Fatalf("temporary output leaked: %v, %v", entries, err)
	}
}

func TestRunDoesNotFinishMeasurementWhenCanceled(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	stopped := false
	_, err := Run(ctx, Command{Path: "/bin/sh", Args: []string{"-c", "sleep 10"}, Timeout: time.Second, Measure: func(time.Duration) func() { cancel(); return func() { stopped = true } }})
	if !errors.Is(err, context.Canceled) || stopped {
		t.Fatalf("wait error=%v completed measurement=%t", err, stopped)
	}
}

func TestRunCanStreamOutputToCaller(t *testing.T) {
	var stdout strings.Builder
	result, err := Run(t.Context(), Command{Path: "/bin/sh", Args: []string{"-c", "printf streamed; printf captured >&2"}, Timeout: time.Second, Stdout: &stdout})
	if err != nil || stdout.String() != "streamed" || len(result.Stdout) != 0 || string(result.Stderr) != "captured" {
		t.Fatalf("stdout=%q result=%+v err=%v", stdout.String(), result, err)
	}
}
