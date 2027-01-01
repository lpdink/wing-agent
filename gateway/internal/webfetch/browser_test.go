package webfetch

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func browserTestChrome(t *testing.T) string {
	t.Helper()
	if os.Getuid() == 0 && runtime.GOOS == "linux" {
		t.Skip("Chrome cannot run sandboxed as root")
	}
	for _, name := range []string{"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "google-chrome", "chromium", "chromium-browser"} {
		if p, err := exec.LookPath(name); err == nil {
			return p
		}
	}
	t.Skip("sandboxed Chrome not installed")
	return ""
}

func TestBrowserPathIgnoresWorkspace(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	t.Setenv("PATH", dir+":.")
	for _, name := range []string{"google-chrome", "chromium", "microsoft-edge"} {
		if err := os.WriteFile(name, []byte("unused"), 0700); err != nil {
			t.Fatal(err)
		}
	}
	path, err := browserPath(t.Context())
	if path == "" {
		if err == nil {
			t.Fatal("missing reason for unavailable browser")
		}
	} else if err != nil || !filepath.IsAbs(path) || strings.HasPrefix(path, dir) {
		t.Fatalf("unexpected browser %q, %v", path, err)
	}
	if trustedBrowserTarget(filepath.Join(dir, "chromium")) {
		t.Fatal("trusted workspace executable")
	}
}

// Never forward requests, including Chrome's own startup traffic.
func browserTestProxy(t *testing.T, handler http.HandlerFunc) string {
	t.Helper()
	s := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != "GET" || r.Host != strings.TrimPrefix(browserTestOrigin, "http://") || !r.URL.IsAbs() {
			http.Error(w, "blocked", http.StatusForbidden)
			return
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		handler(w, r)
	}))
	t.Cleanup(s.Close)
	return s.URL
}

const browserTestOrigin = "http://127.0.0.1:18080"

func TestBrowserRender(t *testing.T) {
	var fetched atomic.Bool
	proxy := browserTestProxy(t, func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/":
			http.Redirect(w, r, "/app", http.StatusFound)
		case "/app":
			fmt.Fprint(w, `<title>Test page</title><base href="/docs/"><style>.gone {display:none}</style>
<main><div class="gone">secret-hidden</div><p style="opacity:0">secret-opacity</p>
<p style="visibility:hidden">secret-invisible</p><details><summary>Show</summary>secret-closed</details>
<template>secret-state</template><iframe src="/missing"></iframe>
<article id="app" data-state="secret-data">Loading...</article></main>
<script>
  if (typeof RTCPeerConnection !== 'undefined') {
    const rtc = new RTCPeerConnection({iceServers: []});
    rtc.onicecandidate = e => {
      if (e.candidate) document.body.append('secret-ice');
      else { document.body.append('Gathering complete'); rtc.close(); }
    };
    rtc.createDataChannel('test');
    rtc.createOffer().then(offer => rtc.setLocalDescription(offer));
  } else document.body.append('Gathering complete');
  const app = document.getElementById('app');
  setTimeout(async () => {
    const message = await (await fetch('/content')).text();
    history.replaceState(null, '', '/final#code');
    app.innerHTML = '<b slot="title">'+message+'</b><span>secret-unslotted</span>';
    const shadow = app.attachShadow({mode:'open'});
    shadow.innerHTML = '<h1><slot name="title"></slot></h1><pre><code>  first\n    second</code></pre><a href="./go">More</a>';
    setTimeout(() => shadow.querySelector('code').textContent += '\n    完成', 500);
  }, 1300);
  Element.prototype.matches = () => true;
</script>`)
		case "/content":
			fetched.Store(true)
			fmt.Fprint(w, "Dynamic heading")
		default:
			http.NotFound(w, r)
		}
	})
	html, final, err := render(t.Context(), browserTestChrome(t), proxy, browserTestOrigin+"/")
	if err != nil {
		t.Fatal(err)
	}
	if !fetched.Load() || final != browserTestOrigin+"/final#code" {
		t.Fatal("missing proxied request or wrong URL", final)
	}
	for _, want := range []string{
		"<title>Test page</title>", `<base href="` + browserTestOrigin + `/docs/">`, "<main>", "Gathering complete",
		"<h1>", "Dynamic heading", "<pre><code>  first\n    second\n    完成</code></pre>", `<a href="./go">More</a>`,
	} {
		if strings.Count(html, want) != 1 {
			t.Errorf("expected one %q in %s", want, html)
		}
	}
	for _, bad := range []string{"secret-", "<script", "<style", "Loading..."} {
		if strings.Contains(html, bad) {
			t.Errorf("unexpected %q in %s", bad, html)
		}
	}
}

func TestBrowserRejectsFailures(t *testing.T) {
	chrome := browserTestChrome(t)
	proxy := browserTestProxy(t, func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/redirect":
			fmt.Fprint(w, `<body>Wait<script>setTimeout(() => location.replace('/error'), 200)</script>`)
		case "/error":
			http.Error(w, "Long article with a misleading response", http.StatusForbidden)
		case "/partial":
			const fragment = "<main><h1>Reports</h1><p>Partial page.</p></main>"
			w.Header().Set("Content-Range", fmt.Sprintf("bytes 0-%d/200", len(fragment)-1))
			w.WriteHeader(http.StatusPartialContent)
			fmt.Fprint(w, fragment)
		case "/attachment":
			w.Header().Set("Content-Disposition", `attachment; filename="test.html"`)
			fmt.Fprint(w, "download")
		case "/loop":
			http.Redirect(w, r, "/loop", http.StatusFound)
		case "/large":
			fmt.Fprint(w, `<body><script>document.body.textContent='x'.repeat(9*1024*1024)</script>`)
		default:
			http.NotFound(w, r)
		}
	})
	for _, tc := range []struct{ path, reason string }{{"/redirect", "403"}, {"/partial", "206"}, {"/attachment", ""}, {"/loop", "excessive"}, {"/large", "limit"}} {
		t.Run(tc.path[1:], func(t *testing.T) {
			html, final, err := render(t.Context(), chrome, proxy, browserTestOrigin+tc.path)
			if err == nil || !strings.Contains(err.Error(), tc.reason) || html != "" || final != "" {
				t.Fatalf("render returned %d bytes, URL %q, err %v", len(html), final, err)
			}
		})
	}
}

func TestBrowserProxyTLS(t *testing.T) {
	chrome := browserTestChrome(t)
	local := httptest.NewTLSServer(http.NotFoundHandler())
	defer local.Close()
	var connected atomic.Bool
	proxy := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != "CONNECT" || r.Host != "127.0.0.1:18443" {
			http.Error(w, "blocked", http.StatusForbidden)
			return
		}
		conn, _, err := http.NewResponseController(w).Hijack()
		if err != nil {
			t.Error(err)
			return
		}
		defer conn.Close()
		connected.Store(true)
		fmt.Fprint(conn, "HTTP/1.1 200 Connection Established\r\n\r\n")
		server := tls.Server(conn, local.TLS)
		if server.Handshake() == nil {
			t.Error("browser accepted an untrusted certificate")
		}
	}))
	defer proxy.Close()
	_, _, err := render(t.Context(), chrome, proxy.URL, "https://127.0.0.1:18443/")
	if !connected.Load() || err == nil || !strings.Contains(err.Error(), "CERT_") {
		t.Fatalf("CONNECT seen %t, err %v", connected.Load(), err)
	}
}

func TestBrowserCancel(t *testing.T) {
	chrome := browserTestChrome(t)
	dir := t.TempDir()
	t.Setenv("TMPDIR", dir)
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	proxy := browserTestProxy(t, func(w http.ResponseWriter, r *http.Request) { cancel() })
	_, _, err := render(ctx, chrome, proxy, browserTestOrigin+"/")
	if !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
	if entries, err := os.ReadDir(dir); err != nil || len(entries) != 0 {
		t.Fatal(entries, err)
	}
}

func TestBrowserLaunch(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("uses a shell executable")
	}
	dir := t.TempDir()
	t.Setenv("TMPDIR", dir)
	t.Setenv("WING_BROWSER_TEST_SECRET", "secret")
	fake := filepath.Join(dir, "fake")
	script := `#!/bin/sh
{ echo "$WING_BROWSER_TEST_SECRET"; echo "$HOME"; printf '%s\n' "$@"; } > "$0.out"
exit 1
`
	if err := os.WriteFile(fake, []byte(script), 0700); err != nil {
		t.Fatal(err)
	}
	_, _, err := render(t.Context(), fake, "http://127.0.0.1:1234", "https://example.org/")
	if err == nil {
		t.Fatal("missing startup error")
	}
	data, err := os.ReadFile(fake + ".out")
	if err != nil {
		t.Fatal(err)
	}
	args := string(data)
	for _, flag := range []string{
		"--proxy-server=http://127.0.0.1:1234", "--proxy-bypass-list=<-loopback>", "--disable-quic", "--disable-dev-shm-usage",
		"disable_non_proxied_udp", "--remote-debugging-pipe", "--user-data-dir=" + dir,
	} {
		if !strings.Contains(args, flag) {
			t.Errorf("missing %s in %s", flag, args)
		}
	}
	for _, bad := range []string{"secret", "--no-sandbox", "--ignore-certificate-errors", "--disable-web-security", "--remote-debugging-port"} {
		if strings.Contains(args, bad) {
			t.Errorf("unexpected %s in %s", bad, args)
		}
	}
	if !strings.HasPrefix(args, "\n"+dir+"/") {
		t.Fatal("home not isolated", args)
	}
}

func TestBrowserLimits(t *testing.T) {
	for _, amount := range [][2]int64{{513, 0}, {1, 48<<20 + 1}} {
		ctx, stop := context.WithCancelCause(t.Context())
		b := browserBudget{abort: stop}
		b.count(amount[0], amount[1])
		if context.Cause(ctx) == nil {
			t.Fatal("budget did not abort", amount)
		}
		stop(nil)
	}
}

func TestBrowserRequiresExplicitIsolation(t *testing.T) {
	for _, tc := range []struct{ exe, proxy, source string }{
		{"/chrome", "https://localhost:1234", "https://example.org"},
		{"/chrome", "http://example.org:1234", "https://example.org"},
		{"chrome", "http://127.0.0.1:1234", "https://example.org"},
		{"/chrome", "http://127.0.0.1:1234", "file:///tmp/file"},
	} {
		if _, _, err := render(t.Context(), tc.exe, tc.proxy, tc.source); err == nil {
			t.Errorf("accepted %+v", tc)
		}
	}
	t.Setenv("TMPDIR", filepath.Join(t.TempDir(), "missing"))
	if _, _, err := render(t.Context(), "/chrome", "http://127.0.0.1:1234", "https://public.example"); !errors.Is(err, os.ErrNotExist) {
		t.Fatal(err)
	}
}
