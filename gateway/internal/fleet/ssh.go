package fleet

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"math"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
)

const loopback = "127.0.0.1"

type tunnel interface {
	address() string
	done() <-chan struct{}
	close() error
}

type sshTunnel struct {
	master    *sshProcess
	directory string
	port      int
}

func (t *sshTunnel) address() string       { return net.JoinHostPort(loopback, strconv.Itoa(t.port)) }
func (t *sshTunnel) done() <-chan struct{} { return t.master.done }
func (t *sshTunnel) close() error {
	return errors.Join(t.master.terminate(), os.RemoveAll(t.directory))
}

type sshStderr struct {
	mu      sync.Mutex
	buffer  bytes.Buffer
	discard bool
}

func (s *sshStderr) Write(data []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.discard {
		return len(data), nil
	}
	return s.buffer.Write(data)
}

func (s *sshStderr) stopCapture() {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.discard = true
	s.buffer = bytes.Buffer{}
}

type sshProcess struct {
	command *exec.Cmd
	stderr  sshStderr
	done    chan struct{}
	err     error
}

func startSSH(ctx context.Context, args ...string) (*sshProcess, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	cmd := exec.Command("ssh", args...)
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	cmd.Env = append(os.Environ(), "LC_ALL=C", "SSH_ASKPASS_REQUIRE=never")
	cmd.WaitDelay = time.Second
	process := &sshProcess{command: cmd, done: make(chan struct{})}
	cmd.Stderr = &process.stderr
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	go func() {
		process.err = cmd.Wait()
		close(process.done)
	}()
	return process, nil
}

func (p *sshProcess) terminate() error {
	pid := p.command.Process.Pid
	term := signalGroup(pid, syscall.SIGTERM)
	timer := time.NewTimer(time.Second)
	defer timer.Stop()
	select {
	case <-p.done:
	case <-timer.C:
	}
	// ProxyJump and ProxyCommand children share the SSH process group.
	kill := signalGroup(pid, syscall.SIGKILL)
	<-p.done
	return errors.Join(term, kill)
}

func signalGroup(pid int, signal syscall.Signal) error {
	if err := syscall.Kill(-pid, signal); err != nil && !errors.Is(err, syscall.ESRCH) {
		return err
	}
	return nil
}

func (p *sshProcess) diagnostic(fallback string) error {
	// Callers wait for done before reading the captured stderr.
	detail := strings.TrimSpace(p.stderr.buffer.String())
	if detail == "" {
		detail = fallback
	}
	return errors.New(detail)
}

func availablePort() (int, error) {
	listener, err := net.Listen("tcp4", loopback+":0")
	if err != nil {
		return 0, err
	}
	port := listener.Addr().(*net.TCPAddr).Port
	return port, listener.Close()
}

func installForward(ctx context.Context, control string, host hostSpec) (int, error) {
	for range 3 {
		port, err := availablePort()
		if err != nil {
			return 0, err
		}
		forward := fmt.Sprintf("%s:%d:%s:%d", loopback, port, loopback, host.port)
		process, err := startSSH(ctx, "-F", "/dev/null", "-S", control, "-O", "forward", "-L", forward, "--", host.alias)
		if err != nil {
			return 0, err
		}
		select {
		case <-ctx.Done():
			return 0, errors.Join(ctx.Err(), process.terminate())
		case <-process.done:
			if process.err == nil {
				return port, nil
			}
		}
		if _, err := os.Stat(control); err != nil {
			return 0, process.diagnostic("SSH control connection lost")
		}
	}
	return 0, errors.New("SSH could not bind a loopback forwarding port")
}

func openSSH(ctx context.Context, host hostSpec, timeout time.Duration) (_ tunnel, err error) {
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	// OpenSSH control socket paths are short on macOS even when TMPDIR is long.
	directory, err := os.MkdirTemp("/tmp", "wing-fleet-")
	if err != nil {
		return nil, err
	}
	t := &sshTunnel{directory: directory}
	defer func() {
		if err != nil {
			if t.master == nil {
				err = errors.Join(err, os.RemoveAll(directory))
			} else {
				err = errors.Join(err, t.close())
			}
		}
	}()
	control := filepath.Join(directory, "ssh")
	args := []string{"-N", "-T", "-M", "-S", control,
		"-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes", "-o", "ClearAllForwardings=yes",
		"-o", "ControlPersist=no", "-o", "ForkAfterAuthentication=no", "-o", "PermitLocalCommand=no",
		"-o", "RemoteCommand=none", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3",
		"-o", fmt.Sprintf("ConnectTimeout=%.0f", math.Ceil(timeout.Seconds())),
	}
	if host.override.Hostname != "" {
		args = append(args, "-o", "HostName="+host.override.Hostname)
	}
	if host.override.User != "" {
		args = append(args, "-l", host.override.User)
	}
	t.master, err = startSSH(ctx, append(args, "--", host.alias)...)
	if err != nil {
		return nil, err
	}
	ticker := time.NewTicker(50 * time.Millisecond)
	defer ticker.Stop()
	for {
		if _, err := os.Stat(control); err == nil {
			break
		} else if !errors.Is(err, os.ErrNotExist) {
			return nil, err
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-t.master.done:
			return nil, t.master.diagnostic(fmt.Sprintf("SSH exited with code %d", t.master.command.ProcessState.ExitCode()))
		case <-ticker.C:
		}
	}
	t.port, err = installForward(ctx, control, host)
	if err != nil {
		return nil, err
	}
	t.master.stderr.stopCapture()
	return t, nil
}
