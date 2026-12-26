package terminal

import (
	"crypto/rand"
	"encoding/hex"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"syscall"
	"time"

	"golang.org/x/sys/unix"
)

const MaxTerminals = 8
const IdleTTL = 30 * time.Minute

var ErrLimit = errors.New("terminal limit reached")
var ErrMissing = errors.New("terminal not found")

type Service struct {
	mu       sync.Mutex
	terms    map[string]*Terminal
	closing  map[string]chan struct{}
	stopping bool
	onReaped func(id, reason string)
}

func New(onReaped func(id, reason string)) *Service {
	return &Service{terms: make(map[string]*Terminal), closing: make(map[string]chan struct{}), onReaped: onReaped}
}

type CreateOptions struct {
	CWD, Shell *string
	SessionID  *string
	Cols, Rows int
}

type ExitStatus struct {
	Code   *int `json:"code"`
	Signal *int `json:"signal"`
}

type Info struct {
	ID        string      `json:"id"`
	Title     string      `json:"title"`
	CWD       string      `json:"cwd"`
	Shell     string      `json:"shell"`
	PID       int         `json:"pid"`
	Cols      int         `json:"cols"`
	Rows      int         `json:"rows"`
	CreatedAt time.Time   `json:"created_at"`
	Alive     bool        `json:"alive"`
	Exit      *ExitStatus `json:"exit"`
}

func (s *Service) Create(options CreateOptions) (Info, error) {
	if !ValidSize(options.Cols, options.Rows) {
		return Info{}, errors.New("cols and rows must be integers in 1..500")
	}
	cwd, err := workingDirectory(options.CWD)
	if err != nil {
		return Info{}, err
	}
	shell := shellPath(options.Shell)
	s.mu.Lock()
	full := len(s.terms)+len(s.closing) >= MaxTerminals
	s.mu.Unlock()
	if full {
		s.Reap(time.Now())
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.stopping || len(s.terms)+len(s.closing) >= MaxTerminals {
		return Info{}, ErrLimit
	}
	var id string
	for {
		var raw [4]byte
		_, _ = rand.Read(raw[:])
		id = "t-" + hex.EncodeToString(raw[:])
		if s.terms[id] == nil && s.closing[id] == nil {
			break
		}
	}
	file, cmd, err := spawn(shell, cwd, terminalEnv(options.SessionID), options.Cols, options.Rows)
	if err != nil {
		return Info{}, err
	}
	info := Info{ID: id, Title: filepath.Base(shell), CWD: cwd, Shell: shell,
		PID: cmd.Process.Pid, Cols: options.Cols, Rows: options.Rows, CreatedAt: time.Now().UTC(), Alive: true}
	t := &Terminal{info: info, master: file, detachedAt: time.Now(), exited: make(chan struct{}), pumped: make(chan struct{})}
	s.terms[id] = t
	go t.wait(cmd)
	go t.pump()
	return info, nil
}

func terminalEnv(session *string) []string {
	env := os.Environ()
	env = slices.DeleteFunc(env, func(value string) bool {
		key, _, _ := strings.Cut(value, "=")
		return key == "TERM" || key == "COLORTERM" || key == "WING_SESSION_ID"
	})
	env = append(env, "TERM=xterm-256color", "COLORTERM=truecolor")
	for _, key := range []string{"LANG", "LC_ALL"} {
		if _, ok := os.LookupEnv(key); !ok {
			env = append(env, key+"=en_US.UTF-8")
		}
	}
	if session != nil {
		env = append(env, "WING_SESSION_ID="+*session)
	}
	return env
}

func (s *Service) Get(id string) *Terminal {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.terms[id]
}

func (s *Service) List() []Info {
	s.mu.Lock()
	defer s.mu.Unlock()
	infos := make([]Info, 0, len(s.terms))
	for _, term := range s.terms {
		infos = append(infos, term.snapshot())
	}
	slices.SortFunc(infos, func(a, b Info) int { return a.CreatedAt.Compare(b.CreatedAt) })
	return infos
}

func (s *Service) Close(id string) bool {
	s.mu.Lock()
	done, _ := s.beginClose(id, false, time.Time{})
	s.mu.Unlock()
	if done == nil {
		return false
	}
	<-done
	return true
}

// Shutdown hangs up the PTYs and reaps their shells. Independent job groups
// retain their normal hangup semantics across a gateway restart.
func (s *Service) Shutdown() {
	s.mu.Lock()
	s.stopping = true
	for id := range s.terms {
		s.beginClose(id, true, time.Time{})
	}
	done := make([]chan struct{}, 0, len(s.closing))
	for _, closing := range s.closing {
		done = append(done, closing)
	}
	s.mu.Unlock()
	for _, closing := range done {
		<-closing
	}
}

// Reap closes unwatched terminals whose shell has exited or detach has expired.
func (s *Service) Reap(now time.Time) {
	type closing struct {
		id, reason string
		done       <-chan struct{}
	}
	s.mu.Lock()
	var reaped []closing
	if !s.stopping {
		for id := range s.terms {
			if done, reason := s.beginClose(id, false, now); done != nil {
				reaped = append(reaped, closing{id, reason, done})
			}
		}
	}
	s.mu.Unlock()
	for _, closed := range reaped {
		<-closed.done
		if s.onReaped != nil {
			s.onReaped(closed.id, closed.reason)
		}
	}
}

func (s *Service) beginClose(id string, shutdown bool, reapAt time.Time) (<-chan struct{}, string) {
	t := s.terms[id]
	if t == nil {
		return nil, ""
	}
	reason, eligible := t.beginClose(reapAt)
	if !eligible {
		return nil, ""
	}
	delete(s.terms, id)
	done := make(chan struct{})
	s.closing[id] = done
	go func() {
		t.stop(shutdown)
		s.mu.Lock()
		defer s.mu.Unlock()
		delete(s.closing, id)
		close(done)
	}()
	return done, reason
}

func ValidSize(cols, rows int) bool {
	return cols >= 1 && cols <= 500 && rows >= 1 && rows <= 500
}

type Terminal struct {
	mu         sync.Mutex
	inputMu    sync.Mutex
	info       Info
	master     *os.File
	history    history
	viewer     *Viewer
	detachedAt time.Time
	closed     bool
	exited     chan struct{}
	pumped     chan struct{}
}

func (t *Terminal) snapshot() Info {
	t.mu.Lock()
	defer t.mu.Unlock()
	return t.info
}

func (t *Terminal) wait(cmd *exec.Cmd) {
	_ = cmd.Wait()
	status := cmd.ProcessState.Sys().(syscall.WaitStatus)
	exit := &ExitStatus{}
	if status.Signaled() {
		signal := int(status.Signal())
		exit.Signal = &signal
	} else {
		code := status.ExitStatus()
		exit.Code = &code
	}
	t.mu.Lock()
	t.info.Exit, t.info.Alive = exit, false
	close(t.exited)
	t.mu.Unlock()
}

func (t *Terminal) pump() {
	buf := make([]byte, OutputFrameBytes)
	for {
		_ = t.master.SetReadDeadline(time.Now().Add(250 * time.Millisecond))
		n, err := t.master.Read(buf)
		if n > 0 {
			t.appendOutput(buf[:n])
		}
		if err == nil {
			continue
		}
		if errors.Is(err, os.ErrDeadlineExceeded) {
			select {
			case <-t.exited:
			default:
				continue
			}
		}
		break
	}
	_ = t.master.Close()
	<-t.exited
	t.mu.Lock()
	defer t.mu.Unlock()
	close(t.pumped)
	if t.viewer != nil {
		t.viewer.endOutput(t.info.Exit)
	}
}

func (t *Terminal) appendOutput(data []byte) {
	t.mu.Lock()
	defer t.mu.Unlock()
	t.history.append(data)
	if v := t.viewer; v != nil && !v.queueOutput(data) {
		t.detachViewer(1013, "slow consumer")
	}
}

func (t *Terminal) beginClose(reapAt time.Time) (string, bool) {
	t.mu.Lock()
	defer t.mu.Unlock()
	reason := ""
	if !reapAt.IsZero() {
		switch {
		case t.viewer != nil:
			return "", false
		case !t.info.Alive:
			reason = "exited"
		case reapAt.Sub(t.detachedAt) >= IdleTTL:
			reason = "idle"
		default:
			return "", false
		}
	}
	t.closed = true
	if t.viewer != nil {
		t.detachViewer(1000, "terminal closed")
	}
	return reason, true
}

func (t *Terminal) stop(shutdown bool) {
	_ = t.master.Close()
	pid := t.info.PID
	if shutdown {
		if !waitExit(t.exited, hangupGrace) {
			_ = unix.Kill(-pid, unix.SIGTERM)
			if !waitExit(t.exited, hangupGrace) {
				_ = unix.Kill(-pid, unix.SIGKILL)
			}
		}
	} else if len(terminalGroups(pid)) > 0 {
		time.Sleep(hangupGrace)
		if groups := terminalGroups(pid); len(groups) > 0 {
			signalGroups(groups, unix.SIGTERM)
			time.Sleep(hangupGrace)
			signalGroups(terminalGroups(pid), unix.SIGKILL)
		}
	}
	<-t.pumped
}
