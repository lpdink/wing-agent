package storage

import (
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"syscall"
	"time"
)

// FileStore coordinates writes and snapshot creation within a single gateway.
// A gateway opens one FileStore for the configured sessions directory.
type FileStore struct {
	root string
	// Layout coordinates directory moves with active session I/O. Archive
	// index publication is independent of the live tree.
	layout              sync.RWMutex
	archiveMu           sync.Mutex
	cleanForkStages     sync.Once
	locksMu             sync.Mutex
	locks               map[string]*fileSessionLock
	appendPublish       sync.Map // live owners awaiting confirmation of an append witness
	bindingPublish      sync.Map // canonical ID to unconfirmed bindingPublication
	archiveGeneration   map[string]uint64
	generation          uint64
	writeHistory        func(*os.File, []byte) (int, error)
	syncHistory         func(*os.File) error
	syncAppendHistory   func(*os.File) error
	syncBindingDir      func(string) error
	syncAppendDir       func(string) error
	syncAppendIntent    func(*os.File) error
	unlinkAppendIntent  func(string) error
	unlinkBindingIntent func(string) error
	truncateHistory     func(*os.File, int64) error
	unlinkHistory       func(string) error
	writeArchiveIndex   func(string, []byte) error
	onError             func(kind string)
	onAppend            func(time.Duration, int64)
}

// ObserveErrors installs the error observer before the store serves requests.
func (s *FileStore) ObserveErrors(report func(kind string)) { s.onError = report }

func (s *FileStore) recordError(kind string) {
	if s.onError != nil {
		s.onError(kind)
	}
}

type fileSessionLock struct {
	mu    sync.Mutex
	users int
}

// NewFile binds a filesystem backend without creating any directories.
func NewFile(root string) (*FileStore, error) {
	if root == "" {
		return nil, errors.New("empty session storage root")
	}
	if !filepath.IsAbs(root) {
		cwd, err := os.Getwd()
		if err != nil {
			return nil, err
		}
		root = pathIn(cwd, root)
	}
	return &FileStore{
		root:                root,
		locks:               make(map[string]*fileSessionLock),
		archiveGeneration:   make(map[string]uint64),
		writeHistory:        (*os.File).Write,
		syncHistory:         (*os.File).Sync,
		syncAppendHistory:   syncAppendHistory,
		syncBindingDir:      syncDirectory,
		syncAppendDir:       syncDirectory,
		syncAppendIntent:    syncAppendWitness,
		unlinkAppendIntent:  syscall.Unlink,
		unlinkBindingIntent: syscall.Unlink,
		truncateHistory:     (*os.File).Truncate,
		unlinkHistory:       syscall.Unlink,
		writeArchiveIndex:   atomicWrite,
	}, nil
}

func (*FileStore) Name() string     { return "file" }
func (*FileStore) Durable() bool    { return true }
func (*FileStore) Archivable() bool { return true }

// pathIn keeps the configured root's symlink and parent components for kernel resolution.
func pathIn(dir, name string) string {
	return strings.TrimRight(dir, string(os.PathSeparator)) + string(os.PathSeparator) + name
}

func stat(path string) (os.FileInfo, error) {
	info, err := os.Stat(path)
	if errors.Is(err, fs.ErrNotExist) {
		return nil, nil
	}
	return info, err
}

// realDirectory checks the directory entry itself. Session names and reserved
// children of the configured root do not redirect to another directory.
func realDirectory(path string) (bool, error) {
	info, err := os.Lstat(path)
	if errors.Is(err, fs.ErrNotExist) {
		return false, nil
	}
	return err == nil && info.IsDir(), err
}

func mkdirDirectory(path string) error {
	err := os.Mkdir(path, 0o777)
	if errors.Is(err, fs.ErrExist) {
		if real, inspectErr := realDirectory(path); inspectErr != nil {
			return inspectErr
		} else if real {
			return nil
		}
	}
	return err
}

// diskName prefers an exact directory entry, then checks filesystem aliases by inode.
func diskName(dir, name string, mode fs.FileMode) (string, error) {
	info, err := os.Lstat(pathIn(dir, name))
	if errors.Is(err, fs.ErrNotExist) {
		return "", nil
	}
	if err != nil || info.Mode().Type() != mode {
		return "", err
	}
	if mode == fs.ModeDir {
		if exact, err := exactDirectoryName(dir, name); exact != "" || err != nil {
			return exact, err
		}
	}
	// Alias lookup keeps the sorted order for candidates sharing an inode.
	entries, err := os.ReadDir(dir)
	if err != nil {
		return "", err
	}
	for _, entry := range entries {
		if entry.Name() == name {
			return name, nil
		}
	}
	for _, entry := range entries {
		if !validName(entry.Name()) {
			continue
		}
		other, err := os.Lstat(pathIn(dir, entry.Name()))
		if err == nil && os.SameFile(info, other) {
			return entry.Name(), nil
		}
	}
	return "", nil
}

func exactDirectoryName(dir, name string) (string, error) {
	root, err := os.Open(dir)
	if err != nil {
		return "", err
	}
	defer root.Close()
	for {
		batch, err := root.Readdirnames(128)
		if err != nil && !errors.Is(err, io.EOF) {
			return "", err
		}
		if slices.Contains(batch, name) {
			return name, nil
		}
		if errors.Is(err, io.EOF) {
			return "", nil
		}
	}
}

// ResolveID returns the disk spelling of a live directory, including an empty claim.
func (s *FileStore) ResolveID(id string) (string, error) {
	if err := ValidateSessionID(id); err != nil {
		return "", err
	}
	s.layout.RLock()
	defer s.layout.RUnlock()
	return diskName(s.root, id, fs.ModeDir)
}

// ClaimID reserves a live directory and returns its canonical spelling.
func (s *FileStore) ClaimID(id string) (string, error) {
	if err := ValidateSessionID(id); err != nil {
		return "", err
	}
	s.layout.RLock()
	defer s.layout.RUnlock()
	real, err := s.canonicalID(id, true, false, nil)
	if err != nil {
		return "", err
	}
	return s.claim(real)
}

func (s *FileStore) claim(id string) (string, error) {
	if err := os.MkdirAll(s.root, 0o777); err != nil {
		return "", err
	}
	if err := mkdirDirectory(pathIn(s.root, id)); err != nil {
		return "", err
	}
	real, err := diskName(s.root, id, fs.ModeDir)
	if real == "" && err == nil {
		err = fmt.Errorf("claimed session directory %q unavailable: %w", id, fs.ErrNotExist)
	}
	return real, err
}

func (s *FileStore) canonicalID(id string, write, create bool, generation *uint64) (string, error) {
	if write {
		archived, err := s.resolveArchived(id)
		if err != nil {
			return "", err
		}
		if archived != "" {
			return "", ErrArchived
		}
	}
	real, err := diskName(s.root, id, fs.ModeDir)
	if err != nil {
		return "", err
	}
	if real != "" {
		id = real
	}
	if generation != nil && s.archiveGeneration[id] > *generation {
		return "", ErrSealed
	}
	if real == "" && create {
		if _, pending := s.appendPublish.Load(id); !pending {
			return s.claim(id)
		}
	}
	return id, nil
}

func (s *FileStore) lockSession(id string, write, create bool) (string, func(), error) {
	s.layout.RLock()
	real, err := s.canonicalID(id, write, create, nil)
	if err != nil {
		s.layout.RUnlock()
		return "", nil, err
	}
	return real, s.lockCanonical(real), nil
}

// lockCanonical takes ownership of the layout read lock.
func (s *FileStore) lockCanonical(id string) func() {
	s.locksMu.Lock()
	lock := s.locks[id]
	if lock == nil {
		lock = &fileSessionLock{}
		s.locks[id] = lock
	}
	lock.users++
	s.locksMu.Unlock()
	lock.mu.Lock()
	return func() {
		lock.mu.Unlock()
		s.locksMu.Lock()
		lock.users--
		if lock.users == 0 {
			delete(s.locks, id)
		}
		s.locksMu.Unlock()
		s.layout.RUnlock()
	}
}

func (s *FileStore) OpenLog(id string) (MessageLog, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	s.layout.RLock()
	defer s.layout.RUnlock()
	id, err := s.canonicalID(id, true, false, nil)
	if err != nil {
		return nil, err
	}
	return &fileLog{store: s, id: id, generation: s.generation}, nil
}

func (s *FileStore) RequiresRecovery(id string) (bool, error) {
	var confirmed historyBatch
	defer func() { s.recordAppend(confirmed) }()
	if err := ValidateSessionID(id); err != nil {
		return false, err
	}
	id, unlock, err := s.lockSession(id, false, false)
	if err != nil {
		return false, err
	}
	defer unlock()
	if s.bindingPublication(id).owner != nil {
		return true, nil
	}
	dir := pathIn(s.root, id)
	exists, err := realDirectory(dir)
	if err != nil || !exists {
		return false, err
	}
	appendIntent, err := liveAppendIntent(dir)
	if err != nil {
		return true, errors.Join(ErrRecoveryRequired, err)
	}
	if _, recovering, err := s.appendBoundary(id, dir, appendIntent, true); err != nil || recovering {
		return true, err
	}
	intent, err := liveBindingState(dir)
	if err != nil || (intent != nil && intent.staged) {
		return intent != nil, err
	}
	err = s.confirmBindingRead(id, dir, intent, &confirmed)
	return err != nil, err
}

func historyRecoveryError(id string, offset int64, cause error) error {
	return fmt.Errorf("%w for %q at offset %d: %w", ErrRecoveryRequired, id, offset, cause)
}
