// Package process runs cancellable POSIX commands in their own sessions.
package process

import (
	"context"
	"errors"
	"io"
	"os"
	"os/exec"
	"syscall"
	"time"
)

// Command describes a process and the budget for its foreground execution.
// Measure, if set, begins after spawn and returns the callback for exit or timeout.
type Command struct {
	Path    string
	Args    []string
	Dir     string
	Env     []string
	Timeout time.Duration
	Measure func(time.Duration) func()
	TempDir string
	// Stdout and Stderr can stream directly to a caller-provided writer.
	// Writers must finish promptly. The corresponding result bytes are empty.
	Stdout, Stderr io.Writer
}

// Result contains captured output, including any output produced before timeout.
type Result struct {
	Stdout, Stderr       []byte
	StdoutCut, StderrCut bool
	ExitCode             int
	Elapsed              time.Duration
}

// ErrTimeout signals that the command exhausted its own budget.
var ErrTimeout = errors.New("process timed out")

// Run holds the group leader unreaped until the last possible group signal.
// This keeps the group's numeric ID reserved even if only a descendant is alive.
func Run(ctx context.Context, spec Command) (Result, error) {
	if err := ctx.Err(); err != nil {
		return Result{}, err
	}
	stdout, outWriter, err := os.Pipe()
	if err != nil {
		return Result{}, err
	}
	defer stdout.Close()
	defer outWriter.Close()
	stderr, errWriter, err := os.Pipe()
	if err != nil {
		return Result{}, err
	}
	defer stderr.Close()
	defer errWriter.Close()

	cmd := exec.Command(spec.Path, spec.Args...)
	cmd.Dir, cmd.Env = spec.Dir, spec.Env
	cmd.Stdout, cmd.Stderr = outWriter, errWriter
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	started := time.Now()
	if err := ctx.Err(); err != nil {
		return Result{}, err
	}
	if err := cmd.Start(); err != nil {
		return Result{}, err
	}
	outWriter.Close()
	errWriter.Close()
	out, errOut := captureBuffer{scratchDir: spec.TempDir}, captureBuffer{scratchDir: spec.TempDir}
	defer out.close()
	defer errOut.close()
	outSink, errSink := spec.Stdout, spec.Stderr
	if outSink == nil {
		outSink = &out
	}
	if errSink == nil {
		errSink = &errOut
	}
	outDone, errDone := make(chan error, 1), make(chan error, 1)
	go capture(stdout, outSink, outDone)
	go capture(stderr, errSink, errDone)
	drained := make(chan struct{})
	var captureErr error
	var stdoutCut, stderrCut bool
	go func() {
		outErr, errErr := <-outDone, <-errDone
		stdoutCut, stderrCut = errors.Is(outErr, os.ErrClosed), errors.Is(errErr, os.ErrClosed)
		if stdoutCut {
			outErr = nil
		}
		if stderrCut {
			errErr = nil
		}
		captureErr = errors.Join(outErr, errErr)
		close(drained)
	}()

	pid := cmd.Process.Pid
	exited := make(chan error, 1)
	go func() { exited <- waitExited(pid) }()
	budget := time.NewTimer(spec.Timeout)
	stopMeasure := func() {}
	if spec.Measure != nil {
		if stop := spec.Measure(spec.Timeout); stop != nil {
			stopMeasure = stop
		}
	}

	observed := false
	select {
	case err = <-exited:
		observed = true
	case <-ctx.Done():
		err = ctx.Err()
	case <-budget.C:
		err = ErrTimeout
	}
	budget.Stop()
	if ctx.Err() == nil && (err == nil || errors.Is(err, ErrTimeout)) {
		stopMeasure()
	}
	if err == nil {
		drainLimit := time.NewTimer(time.Second)
		select {
		case <-drained:
		case <-ctx.Done():
		case <-drainLimit.C:
		}
		drainLimit.Stop()
	}
	if ctx.Err() != nil {
		err = ctx.Err()
	}
	kill := err != nil
	select {
	case <-drained:
	default:
		kill = true
	}
	if kill {
		// The child is still waitable and so its PID cannot have been reused.
		_ = syscall.Kill(-pid, syscall.SIGKILL)
		_ = cmd.Process.Kill()
		// A descendant that changed process groups can still hold the pipes.
		select {
		case <-drained:
		case <-time.After(300 * time.Millisecond):
			stdout.Close()
			stderr.Close()
			<-drained
		}
	}
	// Wait for the observer before reaping, so it never observes a reused PID.
	// If the main select consumed its result, it has already stopped observing.
	if !observed {
		<-exited
	}
	waitErr := cmd.Wait()
	exitCode := -1
	if cmd.ProcessState != nil {
		status := cmd.ProcessState.Sys().(syscall.WaitStatus)
		exitCode = status.ExitStatus()
		if status.Signaled() {
			exitCode = -int(status.Signal())
		}
	}
	var exitErr *exec.ExitError
	if err == nil && waitErr != nil && !errors.As(waitErr, &exitErr) {
		err = waitErr
	}
	outBytes, outErr := out.bytes()
	errBytes, errErr := errOut.bytes()
	if err == nil {
		err = errors.Join(captureErr, outErr, errErr)
	}
	return Result{Stdout: outBytes, Stderr: errBytes, StdoutCut: stdoutCut, StderrCut: stderrCut, ExitCode: exitCode, Elapsed: time.Since(started)}, err
}
