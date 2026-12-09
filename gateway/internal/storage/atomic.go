package storage

import (
	"crypto/rand"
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
	info, err := stat(path)
	if err != nil {
		return err
	}
	mode := os.FileMode(0o666)
	if info != nil {
		mode = 0o600
	}
	name := pathIn(dir, ".wing-"+rand.Text())
	file, err := os.OpenFile(name, os.O_WRONLY|os.O_CREATE|os.O_EXCL, mode)
	if err != nil {
		return err
	}
	defer os.Remove(name)
	defer file.Close()
	if err := write(file); err != nil {
		return err
	}
	if info != nil {
		mode = info.Mode() & (os.ModePerm | os.ModeSetuid | os.ModeSetgid | os.ModeSticky)
		if err := file.Chmod(mode); err != nil {
			return err
		}
	}
	if err := sync(file); err != nil {
		return err
	}
	if err := file.Close(); err != nil {
		return err
	}
	if err := os.Rename(name, path); err != nil {
		return fmt.Errorf("publish %s: %w", path, err)
	}
	return nil
}
