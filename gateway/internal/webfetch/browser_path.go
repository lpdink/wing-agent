package webfetch

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"

	"golang.org/x/sys/unix"
)

// Never search PATH or the current directory. Preserve launcher symlinks such as /snap/bin/chromium.
func browserPath(ctx context.Context) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if runtime.GOOS == "linux" && os.Geteuid() == 0 {
		return "", errors.New("the Chrome sandbox requires running the gateway as a non-root user")
	}

	paths := []string{
		"/usr/bin/google-chrome", "/usr/bin/google-chrome-stable", "/opt/google/chrome/google-chrome",
		"/usr/bin/chromium", "/usr/bin/chromium-browser", "/snap/bin/chromium",
		"/usr/bin/microsoft-edge", "/usr/bin/microsoft-edge-stable", "/opt/microsoft/msedge/msedge",
	}
	if runtime.GOOS == "darwin" {
		paths = []string{
			"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
			"/Applications/Chromium.app/Contents/MacOS/Chromium",
			"/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
		}
	}
	for _, path := range paths {
		target, err := filepath.EvalSymlinks(path)
		if err != nil || !trustedBrowserTarget(target) {
			continue
		}
		info, err := os.Stat(target)
		if err == nil && info.Mode().IsRegular() && info.Mode().Perm()&0o002 == 0 && unix.Access(target, unix.X_OK) == nil {
			return path, nil
		}
	}
	return "", errors.New("no usable Chrome, Chromium or Edge found in system locations")
}

func trustedBrowserTarget(path string) bool {
	if runtime.GOOS == "darwin" {
		return strings.HasPrefix(path, "/Applications/")
	}
	return strings.HasPrefix(path, "/usr/bin/") || strings.HasPrefix(path, "/usr/lib/") ||
		strings.HasPrefix(path, "/usr/lib64/") || strings.HasPrefix(path, "/opt/google/") ||
		strings.HasPrefix(path, "/opt/microsoft/") || strings.HasPrefix(path, "/snap/")
}
