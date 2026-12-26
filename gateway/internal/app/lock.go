package app

import (
	"errors"
	"fmt"
	"os"
	"syscall"
)

// Lock the directory inode so path aliases contend and no lock file appears in
// persisted session listings. Process exit releases the lock after a fast stop.
func lockDirectory(path string, alreadyLocked *os.File) (*os.File, error) {
	if err := os.MkdirAll(path, 0o777); err != nil {
		return nil, err
	}
	dir, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	if alreadyLocked != nil {
		lockedInfo, lockedErr := alreadyLocked.Stat()
		info, statErr := dir.Stat()
		if err := errors.Join(lockedErr, statErr); err != nil {
			_ = dir.Close()
			return nil, err
		}
		if os.SameFile(lockedInfo, info) {
			return nil, dir.Close()
		}
	}
	for {
		err = syscall.Flock(int(dir.Fd()), syscall.LOCK_EX|syscall.LOCK_NB)
		if !errors.Is(err, syscall.EINTR) {
			break
		}
	}
	if err != nil {
		_ = dir.Close()
		return nil, fmt.Errorf("lock gateway data directory %q: %w", path, err)
	}
	return dir, nil
}

func closeDirectory(file *os.File) error {
	if file == nil {
		return nil
	}
	return file.Close()
}
