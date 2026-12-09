package settings

import (
	"errors"
	"fmt"
	"os"
	"os/user"
	"path/filepath"
	"strings"
)

func atomicWrite(path string, contents []byte) error {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	mode := os.FileMode(0o600)
	if info, err := os.Stat(path); err == nil {
		mode = info.Mode().Perm()
	} else if !errors.Is(err, os.ErrNotExist) {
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
	return os.Rename(file.Name(), path)
}

func expandUser(path string) (string, error) {
	if !strings.HasPrefix(path, "~") {
		return path, nil
	}
	name, tail, _ := strings.Cut(path[1:], "/")
	var home string
	var err error
	if name == "" {
		home, err = os.UserHomeDir()
	} else {
		var account *user.User
		account, err = user.Lookup(name)
		if err == nil {
			home = account.HomeDir
		}
	}
	if err != nil || home == "" {
		return "", fmt.Errorf("could not determine home directory for %q", path)
	}
	if tail == "" {
		return home, nil
	}
	return strings.TrimRight(home, "/") + "/" + tail, nil
}
