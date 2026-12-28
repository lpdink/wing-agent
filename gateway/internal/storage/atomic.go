package storage

import (
	"crypto/rand"
	"errors"
	"fmt"
	"os"
	"path/filepath"
)

func atomicWrite(path string, data []byte) error {
	return publishFile(path, func(file *os.File) error {
		_, err := file.Write(data)
		return err
	}, (*os.File).Sync)
}

func publishFile(path string, write func(*os.File) error, sync func(*os.File) error) error {
	dir, _ := filepath.Split(path)
	if err := os.MkdirAll(dir, 0o777); err != nil {
		return err
	}
	return replaceFile(path, pathIn(dir, ".wing-"+rand.Text()), write, sync)
}

func replaceFile(path, name string, write func(*os.File) error, sync func(*os.File) error) error {
	if err := stageFile(path, name, write, sync); err != nil {
		return err
	}
	defer os.Remove(name)
	if err := os.Rename(name, path); err != nil {
		return fmt.Errorf("publish %s: %w", path, err)
	}
	return nil
}

// stageFile creates and syncs a private replacement with the destination mode.
func stageFile(path, name string, write func(*os.File) error, sync func(*os.File) error) (err error) {
	info, err := stat(path)
	if err != nil {
		return err
	}
	mode := os.FileMode(0o666)
	if info != nil {
		mode = 0o600
	}
	file, err := os.OpenFile(name, os.O_WRONLY|os.O_CREATE|os.O_EXCL, mode)
	if err != nil {
		return err
	}
	defer func() {
		err = errors.Join(err, file.Close())
		if err != nil {
			_ = os.Remove(name)
		}
	}()
	if err := write(file); err != nil {
		return err
	}
	if info != nil {
		mode = info.Mode() & (os.ModePerm | os.ModeSetuid | os.ModeSetgid | os.ModeSticky)
		if err := file.Chmod(mode); err != nil {
			return err
		}
	}
	return sync(file)
}

func syncDirectory(dir string) error {
	file, err := os.Open(dir)
	if err != nil {
		return err
	}
	defer file.Close()
	return file.Sync()
}
