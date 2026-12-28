package app

import (
	"fmt"
	"log/slog"
	"strconv"
	"syscall"

	"golang.org/x/sys/unix"
)

const nofileFloor = 16384

type nofileStatus struct {
	limits          syscall.Rlimit
	readErr, setErr error
}

func adjustNoFile() nofileStatus {
	var status nofileStatus
	status.readErr = syscall.Getrlimit(syscall.RLIMIT_NOFILE, &status.limits)
	if status.readErr != nil {
		return status
	}
	limits := status.limits
	target := min(nofileFloor, limits.Max)
	if limits.Cur == unix.RLIM_INFINITY || limits.Cur < target {
		limits.Cur = target
	}
	// Setrlimit also keeps Go from resetting the inherited child limit on exec.
	status.setErr = syscall.Setrlimit(syscall.RLIMIT_NOFILE, &limits)
	if status.setErr == nil {
		status.limits = limits
	}
	return status
}

func (status nofileStatus) log(logger *slog.Logger) {
	if status.readErr != nil {
		logger.Warn("cannot read the fd limit", "error", status.readErr)
		return
	}
	if status.setErr != nil {
		logger.Warn("cannot set the fd limit", "error", status.setErr)
	}
	soft, hard := status.limits.Cur, status.limits.Max
	logger.Info(fmt.Sprintf("fd soft limit: %s (hard=%s, floor=%d)", formatFDLimit(soft), formatFDLimit(hard), nofileFloor))
	if soft < nofileFloor {
		logger.Warn("fd soft limit is below the 16384 floor. On macOS use `sudo launchctl limit maxfiles 65536 200000`, on Linux check `ulimit -Hn`.",
			"soft", soft, "hard", formatFDLimit(hard))
	}
}

func formatFDLimit(value uint64) string {
	if value == unix.RLIM_INFINITY {
		return "unlimited"
	}
	return strconv.FormatUint(value, 10)
}
