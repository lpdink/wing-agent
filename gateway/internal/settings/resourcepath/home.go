package resourcepath

import (
	"fmt"
	"os"
	"os/user"
	"strings"
)

// ExpandUser expands an initial tilde or named user home.
func ExpandUser(path string) (string, error) {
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
