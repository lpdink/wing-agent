//go:build wing_probe_coverage && unix

package probecov

import (
	"errors"
	"log/slog"
	"os"
	"os/signal"
	"runtime/coverage"
	"strings"
	"sync"
	"syscall"
)

// Start returns a flush function for graceful shutdown. On fast teardown,
// probe requests a snapshot before killing the gateway process group.
func Start() func() {
	directory := os.Getenv("GOCOVERDIR")
	switch strings.ToLower(strings.TrimSpace(os.Getenv("WING_PROBE_COVERAGE"))) {
	case "1", "true", "yes":
		if directory == "" {
			return func() {}
		}
	default:
		return func() {}
	}

	fastStop := make(chan os.Signal, 1)
	done := make(chan struct{})
	var flushOnce sync.Once
	flush := func() {
		flushOnce.Do(func() {
			result := "ok"
			if err := errors.Join(coverage.WriteMetaDir(directory), coverage.WriteCountersDir(directory)); err != nil {
				slog.Error("flush gateway coverage", "error", err)
				result = err.Error()
			}
			// The launcher records this path independently of the counters directory.
			if receipt := os.Getenv("WING_PROBE_COVERAGE_RECEIPT"); receipt != "" {
				if err := os.WriteFile(receipt, []byte(result+"\n"), 0o600); err != nil {
					slog.Error("record gateway coverage result", "error", err)
				}
			}
			signal.Stop(fastStop)
			close(done)
		})
	}
	signal.Notify(fastStop, syscall.SIGUSR1)
	go func() {
		select {
		case <-fastStop:
			flush()
			if err := syscall.Kill(os.Getpid(), syscall.SIGKILL); err != nil {
				slog.Error("finish probe fast shutdown", "error", err)
			}
		case <-done:
		}
	}()
	return flush
}
