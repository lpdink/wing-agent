package app

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"

	"golang.org/x/sys/unix"
)

const coreLockName = "gateway.lock"
const sessionsLockName = ".gateway.lock"

var ErrInstanceLocked = errors.New("gateway instance locked")

type lockHolder struct {
	PID       int       `json:"pid"`
	Host      string    `json:"host"`
	Port      int       `json:"port"`
	Version   string    `json:"version"`
	Commit    *string   `json:"commit"`
	StartedAt time.Time `json:"started_at"`
}

type instanceLocks struct {
	core, sessions *os.File
	sessionsInfo   os.FileInfo
	sessionsPath   string
}

func lockInstance(core, sessions string) (*instanceLocks, error) {
	coreLock, err := lockFile(core, coreLockName)
	if err != nil {
		return nil, err
	}
	locks := &instanceLocks{core: coreLock, sessionsPath: sessions}
	defaultPath := filepath.Join(core, "sessions")
	if strings.TrimRight(sessions, "/") != defaultPath && !sameDirectory(sessions, defaultPath) {
		locks.sessions, err = lockFile(sessions, sessionsLockName)
		if err != nil {
			return nil, errors.Join(err, locks.close())
		}
	}
	locks.sessionsInfo, _ = os.Stat(sessions)
	return locks, nil
}

func sameDirectory(a, b string) bool {
	first, err := os.Stat(a)
	if err != nil {
		return false
	}
	second, err := os.Stat(b)
	return err == nil && os.SameFile(first, second)
}

func lockFile(dir, name string) (*os.File, error) {
	if err := os.MkdirAll(dir, 0o777); err != nil {
		return nil, err
	}
	path := dir + "/" + name
	file, err := os.OpenFile(path, os.O_CREATE|os.O_RDWR|unix.O_NOFOLLOW, 0o600)
	if err != nil {
		return nil, err
	}
	for {
		err = unix.Flock(int(file.Fd()), unix.LOCK_EX|unix.LOCK_NB)
		if !errors.Is(err, unix.EINTR) {
			break
		}
	}
	if errors.Is(err, unix.EWOULDBLOCK) {
		err = lockedDiagnostic(path, file)
	}
	if err == nil {
		err = file.Truncate(0)
	}
	if err != nil {
		return nil, errors.Join(fmt.Errorf("lock %s: %w", path, err), file.Close())
	}
	return file, nil
}

func (locks *instanceLocks) identify(holder lockHolder) error {
	for _, file := range []*os.File{locks.core, locks.sessions} {
		if file != nil {
			if err := json.NewEncoder(file).Encode(holder); err != nil {
				return fmt.Errorf("write gateway identity to %s: %w", file.Name(), err)
			}
		}
	}
	return nil
}

func lockedDiagnostic(path string, file *os.File) error {
	data, err := io.ReadAll(io.LimitReader(file, 64<<10))
	var meta lockHolder
	if err != nil || json.Unmarshal(data, &meta) != nil {
		meta = lockHolder{}
	}
	where := "WING_HOME"
	if filepath.Base(path) == sessionsLockName {
		where = "WING_SESSIONS_PATH"
	}
	parts := []string{filepath.Dir(path)}
	if meta.PID != 0 {
		parts = append(parts, fmt.Sprintf("pid %d", meta.PID))
	}
	if meta.Host != "" {
		parts = append(parts, fmt.Sprintf("%s:%d", meta.Host, meta.Port))
	}
	if meta.Version != "" {
		parts = append(parts, meta.Version)
	}
	if len(parts) == 1 {
		parts = append(parts, "占位者未写入身份信息")
	}
	return fmt.Errorf("%w: 另一个 wing-gateway 正在使用同一个 %s（%s）。等它退出，或换一个 %s 再起。",
		ErrInstanceLocked, where, strings.Join(parts, "，"), where)
}

// Setup activation must use the session root covered by the startup locks.
func lockDirectory(path string, locks *instanceLocks) (*os.File, error) {
	if locks.sessionsPath == path {
		if locks.sessionsInfo == nil {
			if err := os.MkdirAll(path, 0o777); err != nil {
				return nil, err
			}
		}
		info, err := os.Stat(path)
		if err != nil {
			return nil, err
		}
		if locks.sessionsInfo == nil || os.SameFile(locks.sessionsInfo, info) {
			locks.sessionsInfo = info
			return nil, nil
		}
	}
	return nil, fmt.Errorf("session storage root changed after startup: %s", path)
}

func closeDirectory(file *os.File) error {
	if file == nil {
		return nil
	}
	return file.Close()
}

func (locks *instanceLocks) close() error {
	return errors.Join(closeDirectory(locks.sessions), closeDirectory(locks.core))
}
