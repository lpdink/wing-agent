package main

import (
	"fmt"
	"os"
	"os/signal"
	"runtime/coverage"
	"sync"
	"syscall"
)

var flushProbeCoverage = sync.OnceFunc(func() {
	if dir := os.Getenv("GOCOVERDIR"); dir != "" {
		if err := coverage.WriteCountersDir(dir); err != nil {
			fmt.Fprintln(os.Stderr, "probe coverage flush:", err)
		}
	}
})

func init() {
	if os.Getenv("WING_PROBE_COVERAGE") != "1" || os.Getenv("GOCOVERDIR") == "" {
		return
	}
	signals := make(chan os.Signal, 1)
	signal.Notify(signals, syscall.SIGUSR1)
	go func() {
		<-signals
		flushProbeCoverage()
		_ = syscall.Kill(os.Getpid(), syscall.SIGKILL)
	}()
}

// Preserve the SIGTERM exit status after the gateway has finished shutting down.
func coverageKill(pid int, sig syscall.Signal) error {
	flushProbeCoverage()
	return syscall.Kill(pid, sig)
}
