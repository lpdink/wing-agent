package terminal

import (
	"errors"
	"os"
	"os/user"
	"path/filepath"
	"strings"
)

func workingDirectory(request *string) (string, error) {
	cwd := "~"
	if request != nil {
		cwd = *request
	}
	if cwd == "" {
		return "", errors.New("cwd must be a directory")
	}
	if strings.HasPrefix(cwd, "~") {
		name, relative, _ := strings.Cut(cwd[1:], "/")
		var err error
		var home string
		if name == "" {
			home, err = os.UserHomeDir()
		} else {
			var u *user.User
			u, err = user.Lookup(name)
			if err == nil {
				home = u.HomeDir
			}
		}
		if err != nil {
			return "", errors.New("could not determine home directory")
		}
		cwd = home + "/" + relative
	}
	if !filepath.IsAbs(cwd) {
		base, err := os.Getwd()
		if err != nil {
			return "", err
		}
		cwd = base + "/" + cwd
	}
	// Let the kernel resolve parent components after following symlinks.
	parts := strings.FieldsFunc(cwd, func(c rune) bool { return c == '/' })
	end := 0
	for _, part := range parts {
		if part != "." {
			parts[end] = part
			end++
		}
	}
	cwd = "/" + strings.Join(parts[:end], "/")
	if info, err := os.Stat(cwd); err != nil || !info.IsDir() {
		return "", errors.New("cwd is not a directory: " + cwd)
	}
	return cwd, nil
}

func shellPath(shell *string) string {
	if shell != nil {
		return *shell
	}
	if inherited := os.Getenv("SHELL"); inherited != "" {
		return inherited
	}
	return "/bin/zsh"
}
