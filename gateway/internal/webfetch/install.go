package webfetch

import (
	"archive/zip"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"time"

	"golang.org/x/sys/unix"
)

const (
	shellVersion = "159.0.8154.112"
	shellBinary  = "chrome-headless-shell"
	maxShellZip  = 160 << 20
	maxShellSize = 384 << 20
)

type shellBuild struct {
	platform, archiveSHA256, treeSHA256 string
}

// Chrome for Testing stable. Pin both the official ZIP and the installed files (including libraries).
var shellBuilds = map[string]shellBuild{
	"linux/amd64": {
		"linux64",
		"698e182d4e1144476a76e1453057a7cd8b4a5532270ff8813942df620b02a802",
		"ab0ff34ebbf19cddef372f9ce20a55f5086d872661f0770a7ab923e8b2861549",
	},
	"darwin/arm64": {
		"mac-arm64",
		"8f64b835cbc04ab0a6f6cf014fcf5b1acd97bc386045e96d5e3d8fddc9714a54",
		"900d5e9d61ae8912b856dd2634bee23ad4336bbbc2221fd9cb02c8f08836be7b",
	},
}

func browserPath(ctx context.Context) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if runtime.GOOS == "linux" && os.Geteuid() == 0 {
		return "", errors.New("the Chrome sandbox requires running the gateway as a non-root user")
	}
	if path := systemBrowser(); path != "" {
		return path, nil
	}
	build, ok := shellBuilds[runtime.GOOS+"/"+runtime.GOARCH]
	if !ok {
		return "", errors.New("no headless shell for this platform; install Chrome, Chromium or Edge")
	}
	cache, err := os.UserCacheDir()
	if err != nil {
		return "", err
	}
	ctx, cancel := context.WithTimeout(ctx, 2*time.Minute)
	defer cancel()
	return build.install(ctx, cache, nil)
}

// Never search PATH or the current directory. Preserve launcher symlinks such as /snap/bin/chromium.
func systemBrowser() string {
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
			return path
		}
	}
	return ""
}

func trustedBrowserTarget(path string) bool {
	if runtime.GOOS == "darwin" {
		return strings.HasPrefix(path, "/Applications/")
	}
	return strings.HasPrefix(path, "/usr/bin/") || strings.HasPrefix(path, "/usr/lib/") ||
		strings.HasPrefix(path, "/usr/lib64/") || strings.HasPrefix(path, "/opt/google/") ||
		strings.HasPrefix(path, "/opt/microsoft/") || strings.HasPrefix(path, "/snap/")
}

func browserCacheDir(cache string) (string, error) {
	if !filepath.IsAbs(cache) {
		return "", errors.New("browser cache requires an absolute user cache directory")
	}
	if err := os.MkdirAll(cache, 0o700); err != nil {
		return "", err
	}
	cache, err := filepath.EvalSymlinks(cache)
	if err != nil {
		return "", err
	}
	// The launcher reopens the executable by name. Other users must not be able to swap a parent.
	for parent := cache; parent != "/"; parent = filepath.Dir(parent) {
		info, err := os.Lstat(parent)
		if err != nil {
			return "", err
		}
		uid := int(info.Sys().(*syscall.Stat_t).Uid)
		shared := info.Mode().Perm()&0o022 != 0 && info.Mode()&os.ModeSticky == 0
		if !info.IsDir() || shared || (uid != 0 && uid != os.Geteuid()) {
			return "", fmt.Errorf("unsafe browser cache parent: %s", parent)
		}
	}
	return filepath.Join(cache, "wing-webfetch"), nil
}

func (b shellBuild) install(ctx context.Context, cache string, transport http.RoundTripper) (string, error) {
	dir, err := browserCacheDir(cache)
	if err != nil {
		return "", err
	}
	if err := os.Mkdir(dir, 0o700); err != nil && !errors.Is(err, fs.ErrExist) {
		return "", err
	}
	lock, err := os.OpenFile(dir, os.O_RDONLY|unix.O_DIRECTORY|unix.O_NOFOLLOW, 0)
	if err != nil {
		return "", err
	}
	defer lock.Close()
	info, err := lock.Stat()
	if err != nil {
		return "", err
	}
	if info.Mode().Perm() != 0o700 || int(info.Sys().(*syscall.Stat_t).Uid) != os.Geteuid() {
		return "", fmt.Errorf("browser cache must be private and owned by the current user: %s", dir)
	}
	if err := lockBrowserCache(ctx, lock); err != nil {
		return "", err
	}
	dest := filepath.Join(dir, shellVersion+"-"+b.platform)
	path := filepath.Join(dest, shellBinary)
	if _, err := os.Lstat(dest); err == nil {
		if err := b.verify(ctx, dest); err != nil {
			if ctx.Err() != nil {
				return "", ctx.Err()
			}
			return "", fmt.Errorf("browser cache verification failed; clear %s to reinstall: %w", dest, err)
		}
		return path, nil
	} else if !errors.Is(err, fs.ErrNotExist) {
		return "", err
	}

	tmp, err := os.MkdirTemp(dir, ".install-")
	if err != nil {
		return "", err
	}
	defer os.RemoveAll(tmp)
	archive := filepath.Join(tmp, "shell.zip")
	name := shellBinary + "-" + b.platform
	url := "https://storage.googleapis.com/chrome-for-testing-public/" + shellVersion + "/" + b.platform + "/" + name + ".zip"
	if err := downloadShell(ctx, transport, url, archive, b.archiveSHA256); err != nil {
		return "", fmt.Errorf("download Chrome Headless Shell %s: %w", shellVersion, err)
	}
	stage := filepath.Join(tmp, name)
	if err := extractShell(ctx, archive, stage); err != nil {
		return "", fmt.Errorf("extract Chrome Headless Shell: %w", err)
	}
	if err := b.verify(ctx, stage); err != nil {
		return "", err
	}
	if err := os.Rename(stage, dest); err != nil {
		return "", err
	}
	return path, nil
}

func lockBrowserCache(ctx context.Context, dir *os.File) error {
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		err := unix.Flock(int(dir.Fd()), unix.LOCK_EX|unix.LOCK_NB)
		if !errors.Is(err, unix.EWOULDBLOCK) && !errors.Is(err, unix.EINTR) {
			return err
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(50 * time.Millisecond):
		}
	}
}

func downloadShell(ctx context.Context, transport http.RoundTripper, url, path, digest string) error {
	client := http.Client{Transport: transport, CheckRedirect: func(*http.Request, []*http.Request) error {
		return http.ErrUseLastResponse
	}}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return err
	}
	resp, err := client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	if resp.ContentLength > maxShellZip {
		return errors.New("browser ZIP too large")
	}
	file, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return err
	}
	h := sha256.New()
	n, err := io.Copy(io.MultiWriter(file, h), io.LimitReader(resp.Body, maxShellZip+1))
	if err := errors.Join(err, file.Close()); err != nil {
		return err
	}
	if n > maxShellZip || fmt.Sprintf("%x", h.Sum(nil)) != digest {
		return errors.New("browser ZIP size or SHA-256 mismatch")
	}
	return ctx.Err()
}

func extractShell(ctx context.Context, archive, stage string) error {
	z, err := zip.OpenReader(archive)
	if err != nil {
		return err
	}
	defer z.Close()
	remaining := uint64(maxShellSize)
	for _, entry := range z.File {
		name, ok := strings.CutPrefix(entry.Name, filepath.Base(stage)+"/")
		if !ok || !fs.ValidPath(name) || !entry.Mode().IsRegular() || entry.UncompressedSize64 > remaining {
			return fmt.Errorf("invalid browser ZIP entry %q", entry.Name)
		}
		remaining -= entry.UncompressedSize64
		path := filepath.Join(stage, name)
		if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
			return err
		}
		src, err := entry.Open()
		if err != nil {
			return err
		}
		dst, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, entry.Mode().Perm()&0o700)
		if err != nil {
			src.Close()
			return err
		}
		_, err = io.Copy(dst, shellReader{ctx, src})
		if err := errors.Join(err, src.Close(), dst.Close()); err != nil {
			return err
		}
	}
	return nil
}

// In WalkDir order, hash each slash-separated relative path, a NUL and the raw SHA-256 of its contents.
func (b shellBuild) verify(ctx context.Context, dir string) error {
	tree := sha256.New()
	remaining := int64(maxShellSize)
	err := filepath.WalkDir(dir, func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		if !d.Type().IsRegular() {
			return fmt.Errorf("unexpected browser cache entry %s", path)
		}
		file, err := os.Open(path)
		if err != nil {
			return err
		}
		h := sha256.New()
		n, err := io.Copy(h, io.LimitReader(shellReader{ctx, file}, remaining+1))
		file.Close()
		if err != nil {
			return err
		}
		remaining -= n
		if remaining < 0 {
			return errors.New("browser cache too large")
		}
		io.WriteString(tree, strings.TrimPrefix(path, dir+"/")+"\x00")
		tree.Write(h.Sum(nil))
		return nil
	})
	if err != nil {
		return err
	}
	if fmt.Sprintf("%x", tree.Sum(nil)) != b.treeSHA256 {
		return errors.New("browser files failed SHA-256 verification")
	}
	return unix.Access(filepath.Join(dir, shellBinary), unix.X_OK)
}

type shellReader struct {
	ctx context.Context
	r   io.Reader
}

func (r shellReader) Read(p []byte) (int, error) {
	if err := r.ctx.Err(); err != nil {
		return 0, err
	}
	return r.r.Read(p)
}
