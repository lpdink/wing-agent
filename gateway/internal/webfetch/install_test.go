package webfetch

import (
	"archive/zip"
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

type shellTransport func(*http.Request) (*http.Response, error)

func (f shellTransport) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func shellFixture(t *testing.T, name string, mode os.FileMode) (shellBuild, []byte) {
	t.Helper()
	var buf bytes.Buffer
	z := zip.NewWriter(&buf)
	h := zip.FileHeader{Name: "chrome-headless-shell-test/" + name}
	h.SetMode(mode)
	w, err := z.CreateHeader(&h)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := io.WriteString(w, "test browser"); err != nil {
		t.Fatal(err)
	}
	if err := z.Close(); err != nil {
		t.Fatal(err)
	}
	tree := sha256.New()
	fmt.Fprintf(tree, "%s\x00%s", shellBinary, sha256.Sum256([]byte("test browser")))
	return shellBuild{"test", fmt.Sprintf("%x", sha256.Sum256(buf.Bytes())), fmt.Sprintf("%x", tree.Sum(nil))}, buf.Bytes()
}

func shellResponse(data []byte) *http.Response {
	return &http.Response{StatusCode: 200, Body: io.NopCloser(bytes.NewReader(data))}
}

func TestShellInstallConcurrent(t *testing.T) {
	cache, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	build, data := shellFixture(t, shellBinary, 0o755)
	var calls atomic.Int32
	started, resume := make(chan struct{}), make(chan struct{})
	transport := shellTransport(func(req *http.Request) (*http.Response, error) {
		if req.URL.String() != "https://storage.googleapis.com/chrome-for-testing-public/"+shellVersion+"/test/chrome-headless-shell-test.zip" {
			t.Errorf("unexpected URL %v", req.URL)
		}
		if calls.Add(1) == 1 {
			close(started)
			<-resume
		}
		return shellResponse(data), nil
	})
	var wg sync.WaitGroup
	dest := filepath.Join(cache, "wing-webfetch", shellVersion+"-test")
	install := func() {
		path, err := build.install(t.Context(), cache, transport)
		if err != nil || path != filepath.Join(dest, shellBinary) {
			t.Errorf("install got %q, %v", path, err)
		}
	}
	done := make(chan struct{})
	wg.Go(func() {
		defer close(done)
		install()
	})
	select {
	case <-started:
	case <-done:
		t.Fatal("installer returned before downloading")
	}
	wg.Go(install)
	ctx, cancel := context.WithTimeout(t.Context(), 20*time.Millisecond)
	defer cancel()
	if _, err := build.install(ctx, cache, transport); !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("waiting on lock: %v", err)
	}
	if _, err := os.Lstat(dest); !os.IsNotExist(err) {
		t.Errorf("incomplete installation visible: %v", err)
	}
	close(resume)
	wg.Wait()
	install()
	if calls.Load() != 1 {
		t.Fatalf("got %d downloads", calls.Load())
	}
	if err := os.WriteFile(filepath.Join(dest, "lib.so"), []byte("unexpected library"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := build.install(t.Context(), cache, transport); err == nil || !strings.Contains(err.Error(), "SHA-256") {
		t.Errorf("modified cache: %v", err)
	}
}

func TestShellInstallFailureCleansStage(t *testing.T) {
	for _, tc := range []struct {
		name, entry string
		mode        os.FileMode
		want        string
	}{
		{"redirect", shellBinary, 0o755, "HTTP 302"},
		{"oversize", shellBinary, 0o755, "too large"},
		{"tamper", shellBinary, 0o755, "SHA-256"},
		{"escape", "../../../outside", 0o600, "invalid browser ZIP"},
		{"symlink", shellBinary, os.ModeSymlink | 0o755, "invalid browser ZIP"},
		{"missing", "other", 0o600, "SHA-256"},
		{"not executable", shellBinary, 0o600, "permission denied"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cache := t.TempDir()
			build, data := shellFixture(t, tc.entry, tc.mode)
			transport := shellTransport(func(req *http.Request) (*http.Response, error) {
				resp := shellResponse(data)
				switch tc.name {
				case "redirect":
					resp.StatusCode = 302
					resp.Header = http.Header{"Location": {"https://example.org/"}}
				case "oversize":
					resp.ContentLength = maxShellZip + 1
				case "tamper":
					data[0]++
				}
				return resp, nil
			})
			if _, err := build.install(t.Context(), cache, transport); err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("want %q, got %v", tc.want, err)
			}
			if files, err := os.ReadDir(filepath.Join(cache, "wing-webfetch")); err != nil || len(files) != 0 {
				t.Fatalf("staging debris: %v, %v", files, err)
			}
			if _, err := os.Lstat(filepath.Join(cache, "outside")); !os.IsNotExist(err) {
				t.Fatalf("archive escaped: %v", err)
			}
		})
	}
}

func TestShellCacheRejectsUnsafeDirectory(t *testing.T) {
	build, _ := shellFixture(t, shellBinary, 0o755)
	transport := shellTransport(func(*http.Request) (*http.Response, error) {
		t.Fatal("download before validating cache")
		return nil, nil
	})
	cache := t.TempDir()
	if err := os.Symlink(t.TempDir(), filepath.Join(cache, "wing-webfetch")); err != nil {
		t.Fatal(err)
	}
	shared := t.TempDir()
	if err := os.Chmod(shared, 0o777); err != nil {
		t.Fatal(err)
	}
	for _, dir := range []string{".", cache, shared} {
		if _, err := build.install(t.Context(), dir, transport); err == nil {
			t.Errorf("accepted unsafe cache %q", dir)
		}
	}
}

func TestSystemBrowserIgnoresWorkspace(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	t.Setenv("PATH", dir+":.")
	for _, name := range []string{"chrome", "google-chrome", "chromium", "microsoft-edge"} {
		if err := os.WriteFile(name, []byte("unused"), 0o700); err != nil {
			t.Fatal(err)
		}
	}
	if got := systemBrowser(); got != "" && (!filepath.IsAbs(got) || strings.HasPrefix(got, dir)) {
		t.Fatalf("unexpected browser %q", got)
	}
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, err := browserPath(ctx); !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
}

func TestShellInstallCancelledDownload(t *testing.T) {
	cache := t.TempDir()
	build, data := shellFixture(t, shellBinary, 0o755)
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	transport := shellTransport(func(req *http.Request) (*http.Response, error) {
		cancel()
		return shellResponse(data), nil
	})
	if _, err := build.install(ctx, cache, transport); !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
	if files, err := os.ReadDir(filepath.Join(cache, "wing-webfetch")); err != nil || len(files) != 0 {
		t.Fatalf("staging debris: %v, %v", files, err)
	}
}

func TestShellBadDownloadAndCache(t *testing.T) {
	ctx := t.Context()
	dir := t.TempDir()
	target := filepath.Join(dir, "download")
	if err := downloadShell(ctx, nil, "http://%zz", target, ""); err == nil {
		t.Fatal("invalid URL")
	}
	offline := shellTransport(func(*http.Request) (*http.Response, error) { return nil, io.ErrUnexpectedEOF })
	if err := downloadShell(ctx, offline, "https://public.example", target, ""); !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatal(err)
	}
	build, data := shellFixture(t, shellBinary, 0o700)
	transport := shellTransport(func(*http.Request) (*http.Response, error) { return shellResponse(data), nil })
	if err := downloadShell(ctx, transport, "https://public.example", dir, ""); err == nil {
		t.Fatal("directory accepted as file")
	}
	if err := os.WriteFile(target, []byte("not a zip"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := extractShell(ctx, target, dir); err == nil {
		t.Fatal("invalid zip")
	}
	if err := os.Symlink(target, filepath.Join(dir, "link")); err != nil {
		t.Fatal(err)
	}
	if err := build.verify(ctx, dir); err == nil || !strings.Contains(err.Error(), "unexpected") {
		t.Fatal(err)
	}
	if _, err := browserCacheDir(target); err == nil {
		t.Fatal("cache is not a directory")
	}
	if trustedBrowserTarget("/tmp/untrusted/chrome") {
		t.Fatal("untrusted executable")
	}
	canceled, cancel := context.WithCancel(ctx)
	cancel()
	if _, err := (shellReader{canceled, strings.NewReader("test")}).Read(make([]byte, 1)); !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
	if err := lockBrowserCache(canceled, nil); !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
}

func TestBrowserDiscoveryWithoutCacheHome(t *testing.T) {
	// An unset cache root makes discovery fail locally on hosts without Chrome.
	t.Setenv("HOME", "")
	t.Setenv("XDG_CACHE_HOME", "")
	path, err := browserPath(t.Context())
	if installed := systemBrowser(); installed != "" && !(runtime.GOOS == "linux" && os.Geteuid() == 0) {
		if err != nil || path != installed {
			t.Fatalf("expected %q, got %q, %v", installed, path, err)
		}
	} else if err == nil || path != "" {
		t.Fatalf("unexpected executable %q", path)
	}
}
