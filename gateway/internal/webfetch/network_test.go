package webfetch

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
	"time"
)

func TestPublicURLs(t *testing.T) {
	for _, raw := range []string{
		"file:///etc/passwd", "mailto:user@example.org",
		"http://u:p@example.org/",
		"https://localhost",
		"http://local",
		"https://router.local",
		"https://test.internal",
		"http://127.0.0.1",
		"https://[::ffff:127.0.0.1]",
		"http://[::1]",
		"http://169.254.169.254/",
		"http://100.64.0.1",
		"http://10.0.0.1",
		"http://198.18.1.1",
		"https://[fd00::1]",
		"https://[2001:db8::1]",
		"https://[64:ff9b::a00:1]",
		"http://0x7f.0.0.1",
		"https://example.org:25",
		"https://a..b",
		"https://127.1/",
		"https://example.org/" + strings.Repeat("x", 16384),
	} {
		u, err := url.Parse(raw)
		if err == nil && checkURL(u) == nil {
			t.Errorf("accepted %s", raw)
		}
	}
	for _, raw := range []string{"https://example.org", "http://1.1.1.1/", "https://[2606:4700:4700::1111]/", "https://例子.中国/内容", "https://EXAMPLE.ORG.:443"} {
		u, _ := url.Parse(raw)
		if err := checkURL(u); err != nil {
			t.Errorf("%s: %v", raw, err)
		}
	}
	if err := publicDialer.ControlContext(t.Context(), "tcp4", "1.1.1.1:80", nil); err != nil {
		t.Fatal(err)
	}
	if _, err := dialTunnel(t.Context(), "127.0.0.1:443", nil); !errors.Is(err, errPublic) {
		t.Fatal(err)
	}
}

func testProxyEnv(t *testing.T, upstream string) {
	t.Helper()
	for _, k := range []string{"HTTP_PROXY", "HTTPS_PROXY"} {
		t.Setenv(k, upstream)
		t.Setenv(strings.ToLower(k), upstream)
	}
	t.Setenv("NO_PROXY", "localhost,127.0.0.1")
	t.Setenv("REQUEST_METHOD", "")
}

func TestStaticAndBrowserEgress(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Host != "public.example" && r.Host != "public.example:443" {
			t.Errorf("unexpected host %q", r.Host)
			w.WriteHeader(400)
			return
		}
		if r.Method != "CONNECT" {
			w.Header().Set("Content-Type", "text/html")
			fmt.Fprint(w, "<main><h1>Example</h1><p>Content</p></main>")
			return
		}
		if r.Header.Get("Proxy-Authorization") == "" || r.Header.Get("Authorization") != "" {
			t.Error("wrong proxy credential destination")
		}
		conn, buf, err := http.NewResponseController(w).Hijack()
		if err != nil {
			t.Error(err)
			return
		}
		defer conn.Close()
		io.WriteString(conn, "HTTP/1.1 200 OK\r\n\r\n")
		io.Copy(conn, buf)
	}))
	defer upstream.Close()
	endpoint, _ := url.Parse(upstream.URL)
	endpoint.User = url.UserPassword("proxy", "test")
	testProxyEnv(t, endpoint.String())
	doc, err := Fetch(t.Context(), "http://public.example/")
	if err != nil || doc.Markdown != "# Example\n\nContent" {
		t.Fatalf("%+v %v", doc, err)
	}
	o := newOutbound()
	defer o.close()
	server := httptest.NewServer(o.proxyHandler())
	defer server.Close()
	p, _ := url.Parse(server.URL)
	transport := &http.Transport{Proxy: http.ProxyURL(p)}
	defer transport.CloseIdleConnections()
	client := http.Client{Transport: transport, Timeout: 3 * time.Second}
	for _, tc := range []struct {
		method, host string
		status       int
	}{{"GET", "public.example", 200}, {"GET", "127.0.0.1", 502}, {"POST", "public.example", 403}} {
		req, _ := http.NewRequestWithContext(t.Context(), tc.method, "http://"+tc.host+"/", nil)
		res, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		res.Body.Close()
		if res.StatusCode != tc.status {
			t.Error(tc, res.StatusCode)
		}
	}
	ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
	defer cancel()
	conn, err := dialTunnel(ctx, "public.example:443", p)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	conn.SetDeadline(time.Now().Add(time.Second))
	io.WriteString(conn, "echo\n")
	if line, err := bufio.NewReader(conn).ReadString('\n'); err != nil || line != "echo\n" {
		t.Fatalf("echo: %s %v", line, err)
	}
	for _, target := range []string{"10.0.0.1:443", "public.example:25"} {
		if _, err := dialTunnel(ctx, target, p); err == nil || !strings.Contains(err.Error(), "403") {
			t.Errorf("%s: %v", target, err)
		}
	}
}

func TestBrowserUpstreamFailures(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	for _, s := range []string{"https://localhost", "http://localhost", "socks5://localhost:1080", "other://localhost"} {
		p, _ := url.Parse(s)
		if _, err := dialTunnel(ctx, "public.example:443", p); err == nil {
			t.Errorf("expected %s failure", s)
		}
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(502) }))
	defer server.Close()
	testProxyEnv(t, server.URL)
	o := newOutbound()
	defer o.close()
	r := httptest.NewRequest("CONNECT", "public.example:443", nil)
	w := httptest.NewRecorder()
	o.tunnel(w, r)
	if w.Code != 502 {
		t.Fatal(w.Code)
	}
	o.proxied.Proxy = func(*http.Request) (*url.URL, error) { return nil, errors.New("bad proxy") }
	if _, err := o.route(r); err == nil {
		t.Fatal("missing proxy configuration error")
	}
	o.proxied.Proxy = http.ProxyURL(nil)
	o.direct.DialContext = func(context.Context, string, string) (net.Conn, error) { return nil, errPublic }
	if _, err := o.RoundTrip(httptest.NewRequest("GET", "http://public.example", nil)); err == nil {
		t.Fatal("dial failure lost")
	}
	if _, _, err := o.browser(ctx, "http://public.example"); err == nil {
		t.Fatal("canceled render succeeded")
	}
}

func TestAnonymousBrowserFallback(t *testing.T) {
	chrome := browserTestChrome(t)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Host != "public.example" || r.Method != "GET" {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		if r.URL.Path == "/task.js" {
			w.Header().Set("Content-Type", "text/javascript")
			io.WriteString(w, `fetch('/worker').then(r=>postMessage(r.status)).catch(e=>postMessage(e.message))`)
			return
		}
		w.Header().Set("Content-Type", "text/html")
		io.WriteString(w, `<body hidden><main><h1>Report</h1><p>Unconfirmed preview</p></main><script>
 window.onerror=(message)=>document.querySelector("main").textContent=message;
 const worker=new Worker('/task.js');
 worker.onerror=e=>document.querySelector("main").textContent="worker error "+e.message;
 worker.onmessage=e=>{
   document.body.hidden=false;
   document.querySelector("main").innerHTML='<h1>Worker</h1><p>Fetched '+e.data+'</p>' +
     '<math display="block" alttext="\\sqrt[3]{x}"><mroot><mi>x</mi><mn>3</mn></mroot></math>' +
     '<math><semantics><mroot><mi>y</mi><mn>3</mn></mroot><annotation encoding="application/x-tex">\\sqrt[3]{y}</annotation></semantics></math>';
 };
 </script>`)
	}))
	defer upstream.Close()
	testProxyEnv(t, upstream.URL)
	o := newOutbound()
	defer o.close()
	u := &url.URL{Scheme: "http", Host: "public.example", Path: "/"}
	doc, err := fetch(t.Context(), u, o, func(ctx context.Context, raw string) (string, string, error) {
		return o.renderWithProxy(ctx, chrome, raw)
	})
	if err != nil || !doc.Rendered || !strings.Contains(doc.Markdown, "Fetched 200") ||
		!strings.Contains(doc.Markdown, "$$\n\\sqrt[3]{x}\n$$") || !strings.Contains(doc.Markdown, `$\sqrt[3]{y}$`) {
		t.Fatalf("%+v %v", doc, err)
	}
}

func TestInterruptedDownload(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == "CONNECT" {
			conn, _, err := http.NewResponseController(w).Hijack()
			if err != nil {
				t.Error(err)
				return
			}
			conn.Close()
			return
		}
		w.Header().Set("Content-Length", "500")
		w.Header().Set("Content-Type", "text/html")
		io.WriteString(w, "<article>A partial body</article>")
	}))
	defer server.Close()
	testProxyEnv(t, server.URL)
	if _, err := Fetch(t.Context(), "http://public.example/"); !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatal(err)
	}
	p, _ := url.Parse(server.URL)
	if _, err := dialTunnel(t.Context(), "public.example:443", p); err == nil {
		t.Fatal("incomplete CONNECT succeeded")
	}
}
