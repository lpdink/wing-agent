package terminal

import (
	"errors"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/creack/pty"
	"golang.org/x/sys/unix"
)

const inputChunkBytes = 64 << 10
const hangupGrace = time.Second

func spawn(shell, cwd string, env []string, cols, rows int) (*os.File, *exec.Cmd, error) {
	master, slave, err := pty.Open()
	if err != nil {
		return nil, nil, err
	}
	defer master.Close()
	defer slave.Close()

	// Hand a nonblocking descriptor to os.NewFile so Close interrupts both
	// directions through the runtime poller, including on viewer replacement.
	fd, err := unix.FcntlInt(master.Fd(), unix.F_DUPFD_CLOEXEC, 0)
	if err != nil {
		return nil, nil, err
	}
	if err := unix.SetNonblock(fd, true); err != nil {
		unix.Close(fd)
		return nil, nil, err
	}
	file := os.NewFile(uintptr(fd), master.Name())
	if err := file.SetDeadline(time.Time{}); err != nil {
		file.Close()
		return nil, nil, err
	}
	if err := resize(file, cols, rows, false); err != nil {
		file.Close()
		return nil, nil, err
	}
	cmd := exec.Command(shell, "-l", "-i")
	cmd.Dir, cmd.Env = cwd, env
	cmd.Stdin, cmd.Stdout, cmd.Stderr = slave, slave, slave
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true, Setctty: true}
	if err := cmd.Start(); err != nil {
		file.Close()
		return nil, nil, err
	}
	return file, cmd, nil
}

func resize(file *os.File, cols, rows int, redraw bool) error {
	raw, err := file.SyscallConn()
	if err != nil {
		return err
	}
	var ioctlErr error
	err = raw.Control(func(fd uintptr) {
		ioctlErr = unix.IoctlSetWinsize(int(fd), unix.TIOCSWINSZ, &unix.Winsize{Col: uint16(cols), Row: uint16(rows)})
		if redraw && ioctlErr == nil {
			if pgrp, err := unix.IoctlGetInt(int(fd), unix.TIOCGPGRP); err == nil && pgrp > 0 {
				_ = unix.Kill(-pgrp, unix.SIGWINCH)
			}
		}
	})
	return errors.Join(err, ioctlErr)
}

func terminalGroups(sid int) map[int]struct{} {
	groups := make(map[int]struct{})
	out, err := exec.Command("/bin/ps", "-ax", "-o", "pid=", "-o", "stat=").Output()
	if err != nil {
		if current, err := unix.Getsid(sid); err == nil && current == sid {
			groups[sid] = struct{}{}
		}
		return groups
	}
	for _, line := range strings.Split(string(out), "\n") {
		fields := strings.Fields(line)
		if len(fields) != 2 || strings.HasPrefix(fields[1], "Z") {
			continue
		}
		pid, err := strconv.Atoi(fields[0])
		if err != nil || pid <= 0 {
			continue
		}
		if current, err := unix.Getsid(pid); err == nil && current == sid {
			if group, err := unix.Getpgid(pid); err == nil && group > 0 {
				groups[group] = struct{}{}
			}
		}
	}
	return groups
}

func signalGroups(groups map[int]struct{}, signal unix.Signal) {
	for group := range groups {
		_ = unix.Kill(-group, signal)
	}
}

func waitExit(exited <-chan struct{}, timeout time.Duration) bool {
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	select {
	case <-exited:
		return true
	case <-timer.C:
		return false
	}
}
