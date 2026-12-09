package storage

import (
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"sync"
)

// FileStore coordinates writes and snapshot creation within a single gateway.
// A gateway opens one FileStore for the configured sessions directory.
type FileStore struct {
	root              string
	mu                sync.Mutex
	recovery          map[string]int64
	archiveGeneration map[string]uint64
	generation        uint64
	syncHistory       func(*os.File) error
	truncateHistory   func(*os.File, int64) error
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
		root:              root,
		recovery:          make(map[string]int64),
		archiveGeneration: make(map[string]uint64),
		syncHistory:       (*os.File).Sync,
		truncateHistory:   (*os.File).Truncate,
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

// diskName prefers an exact directory entry, then checks filesystem aliases by inode.
func diskName(dir, name string, mode fs.FileMode) (string, error) {
	info, err := stat(pathIn(dir, name))
	if err != nil || info == nil || info.Mode().Type() != mode {
		return "", err
	}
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
		other, err := stat(pathIn(dir, entry.Name()))
		if err == nil && other != nil && os.SameFile(info, other) {
			return entry.Name(), nil
		}
	}
	return "", nil
}

// ResolveID returns the disk spelling of a live directory, including an empty claim.
func (s *FileStore) ResolveID(id string) (string, error) {
	if err := ValidateSessionID(id); err != nil {
		return "", err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return diskName(s.root, id, fs.ModeDir)
}

// ClaimID reserves a live directory to resolve aliases before the first write.
func (s *FileStore) ClaimID(id string) (string, error) {
	if err := ValidateSessionID(id); err != nil {
		return "", err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	id, err := s.liveWriteID(id, nil)
	if err != nil {
		return "", err
	}
	return s.claim(id)
}

func (s *FileStore) claim(id string) (string, error) {
	if err := os.MkdirAll(pathIn(s.root, id), 0o777); err != nil {
		return "", err
	}
	return diskName(s.root, id, fs.ModeDir)
}

func (s *FileStore) liveWriteID(id string, generation *uint64) (string, error) {
	archived, err := s.resolveArchived(id)
	if err != nil {
		return "", err
	}
	if archived != "" {
		return "", ErrArchived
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
	return id, nil
}

func (s *FileStore) OpenLog(id string) (MessageLog, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	real, err := diskName(s.root, id, fs.ModeDir)
	if err != nil {
		return nil, err
	}
	if real != "" {
		id = real
	}
	return &fileLog{store: s, id: id, generation: s.generation}, nil
}

func (s *FileStore) RequiresRecovery(id string) (bool, error) {
	if err := ValidateSessionID(id); err != nil {
		return false, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	real, err := diskName(s.root, id, fs.ModeDir)
	if err != nil {
		return false, err
	}
	if real != "" {
		id = real
	}
	_, recovering := s.recovery[id]
	return recovering, nil
}

func (s *FileStore) recoverError(id string, cause error) error {
	return fmt.Errorf("%w for %q at offset %d: %w", ErrRecoveryRequired, id, s.recovery[id], cause)
}
