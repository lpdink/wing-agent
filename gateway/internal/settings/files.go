package settings

import (
	"errors"
	"os"
	"path/filepath"
)

func atomicWrite(path string, contents []byte) error {
	mode := os.FileMode(0o600)
	if info, err := os.Stat(path); err == nil {
		mode = info.Mode().Perm()
	} else if !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return atomicPublish(path, contents, mode, os.Rename)
}

func atomicCreate(path string, contents []byte) error {
	// Linking the synced temporary inode publishes a complete file only if the name is absent.
	return atomicPublish(path, contents, 0o600, os.Link)
}

func atomicPublish(path string, contents []byte, mode os.FileMode, publish func(string, string) error) error {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	file, err := os.CreateTemp(dir, "."+filepath.Base(path)+".*")
	if err != nil {
		return err
	}
	defer os.Remove(file.Name())
	defer file.Close()
	if err := file.Chmod(mode); err != nil {
		return err
	}
	if _, err := file.Write(contents); err != nil {
		return err
	}
	if err := file.Sync(); err != nil {
		return err
	}
	if err := file.Close(); err != nil {
		return err
	}
	return publish(file.Name(), path)
}
