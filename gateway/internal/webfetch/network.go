package webfetch

import (
	"bufio"
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httputil"
	"net/netip"
	"net/url"
	"strings"
	"syscall"
	"time"

	"golang.org/x/net/http/httpproxy"
	"golang.org/x/net/idna"
	"golang.org/x/net/proxy"
)

var errPublic = errors.New("expected a public HTTP(S) URL without credentials on port 80 or 443")

// IsGlobalUnicast includes special-purpose unicast ranges (IANA IPv4/IPv6 registries).
var reserved = []netip.Prefix{
	netip.MustParsePrefix("0.0.0.0/8"), netip.MustParsePrefix("100.64.0.0/10"),
	netip.MustParsePrefix("192.0.0.0/24"), netip.MustParsePrefix("192.0.2.0/24"),
	netip.MustParsePrefix("192.88.99.0/24"), netip.MustParsePrefix("198.18.0.0/15"),
	netip.MustParsePrefix("198.51.100.0/24"), netip.MustParsePrefix("203.0.113.0/24"),
	netip.MustParsePrefix("240.0.0.0/4"), netip.MustParsePrefix("2001::/23"),
	netip.MustParsePrefix("2001:db8::/32"), netip.MustParsePrefix("2002::/16"),
	netip.MustParsePrefix("3fff::/20"),
}

func publicIP(ip netip.Addr) bool {
	ip = ip.Unmap()
	if !ip.IsGlobalUnicast() || ip.IsPrivate() || ip.Zone() != "" || (ip.Is6() && ip.As16()[0]>>5 != 1) {
		return false
	}
	for _, p := range reserved {
		if p.Contains(ip) {
			return false
		}
	}
	return true
}

func checkURL(u *url.URL) error {
	if u == nil || u.Scheme != "http" && u.Scheme != "https" || u.User != nil || u.Opaque != "" || len(u.String()) > 16384 {
		return errPublic
	}
	if port := u.Port(); port != "" && port != "80" && port != "443" {
		return errPublic
	}
	host := u.Hostname()
	if addr, err := netip.ParseAddr(host); err == nil {
		if !publicIP(addr) {
			return errPublic
		}
		return nil
	}
	name, err := idna.Lookup.ToASCII(host)
	if err != nil {
		return errPublic
	}
	name = strings.TrimSuffix(name, ".")
	dot := strings.LastIndexByte(name, '.')
	if dot <= 0 || strings.HasSuffix(name, ".localhost") || strings.HasSuffix(name, ".local") || strings.HasSuffix(name, ".internal") || strings.Contains(name, "..") {
		return errPublic
	}
	// Exclude alternative numeric address spellings accepted by browser URL parsers.
	last := name[dot+1:]
	if last == "" || last[0] < 'a' || last[0] > 'z' {
		return errPublic
	}
	return nil
}

// ControlContext checks the actual resolved socket, including every fallback address.
var publicDialer = net.Dialer{Timeout: 10 * time.Second, ControlContext: func(_ context.Context, _, addr string, _ syscall.RawConn) error {
	p, err := netip.ParseAddrPort(addr)
	if err != nil || !publicIP(p.Addr()) {
		return errPublic
	}
	return nil
}}

type outbound struct{ direct, proxied *http.Transport }

func newOutbound() *outbound {
	d := http.DefaultTransport.(*http.Transport).Clone()
	d.Proxy = nil
	d.DialContext = publicDialer.DialContext
	p := http.DefaultTransport.(*http.Transport).Clone()
	selectProxy := httpproxy.FromEnvironment().ProxyFunc()
	p.Proxy = func(r *http.Request) (*url.URL, error) { return selectProxy(r.URL) }
	return &outbound{d, p}
}

func (o *outbound) close() {
	o.direct.CloseIdleConnections()
	o.proxied.CloseIdleConnections()
}

// An operator-configured proxy is trusted for its own DNS and public egress policy.
func (o *outbound) route(r *http.Request) (*url.URL, error) {
	if err := checkURL(r.URL); err != nil {
		return nil, err
	}
	p, err := o.proxied.Proxy(r)
	if err != nil {
		return nil, errors.New("invalid network proxy configuration")
	}
	return p, nil
}

func (o *outbound) RoundTrip(r *http.Request) (*http.Response, error) {
	p, err := o.route(r)
	if err != nil {
		return nil, err
	}
	if p != nil {
		return o.proxied.RoundTrip(r)
	}
	return o.direct.RoundTrip(r)
}

func (o *outbound) browser(ctx context.Context, raw string) (string, string, error) {
	path, err := browserPath(ctx)
	if err != nil {
		return "", "", err
	}
	return o.renderWithProxy(ctx, path, raw)
}

// Chromium uses a fresh loopback proxy per navigation so subresources and
// redirects pass through the same dial policy as the initial request.
func (o *outbound) renderWithProxy(ctx context.Context, path, raw string) (string, string, error) {
	ctx, cancel := context.WithTimeout(ctx, 25*time.Second)
	defer cancel()
	l, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		return "", "", err
	}
	server := http.Server{
		ReadHeaderTimeout: 5 * time.Second, MaxHeaderBytes: 64 << 10,
		BaseContext: func(net.Listener) context.Context { return ctx }, Handler: o.proxyHandler(),
	}
	go server.Serve(l)
	defer server.Close()
	return render(ctx, path, "http://"+l.Addr().String(), raw)
}

func (o *outbound) proxyHandler() http.Handler {
	handler := &httputil.ReverseProxy{
		Transport:    o,
		Rewrite:      func(r *httputil.ProxyRequest) { r.Out.Host = r.Out.URL.Host },
		ErrorHandler: func(w http.ResponseWriter, _ *http.Request, _ error) { w.WriteHeader(http.StatusBadGateway) },
	}
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodConnect {
			o.tunnel(w, r)
			return
		}
		if r.URL.Scheme != "http" || (r.Method != "GET" && r.Method != "HEAD" && r.Method != "OPTIONS") {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		handler.ServeHTTP(w, r)
	})
}

func (o *outbound) tunnel(w http.ResponseWriter, r *http.Request) {
	r.URL.Scheme = "https"
	p, err := o.route(r)
	if err != nil || r.URL.Port() != "443" {
		w.WriteHeader(http.StatusForbidden)
		return
	}
	upstream, err := dialTunnel(r.Context(), r.URL.Host, p)
	if err != nil {
		w.WriteHeader(http.StatusBadGateway)
		return
	}
	defer upstream.Close()
	client, buf, err := http.NewResponseController(w).Hijack()
	if err != nil {
		return
	}
	defer client.Close()
	stop := context.AfterFunc(r.Context(), func() { client.Close(); upstream.Close() })
	defer stop()
	if _, err = io.WriteString(client, "HTTP/1.1 200 Connection Established\r\n\r\n"); err != nil {
		return
	}
	go func() { io.Copy(upstream, buf.Reader); upstream.Close() }()
	io.Copy(client, upstream)
}

func dialTunnel(ctx context.Context, target string, p *url.URL) (net.Conn, error) {
	if p == nil {
		return publicDialer.DialContext(ctx, "tcp", target)
	}
	d := &net.Dialer{Timeout: 10 * time.Second}
	if p.Scheme == "socks5" || p.Scheme == "socks5h" {
		dial, err := proxy.FromURL(p, d)
		if err != nil {
			return nil, err
		}
		return dial.(proxy.ContextDialer).DialContext(ctx, "tcp", target)
	}
	addr := p.Host
	if p.Port() == "" {
		port := "80"
		if p.Scheme == "https" {
			port = "443"
		}
		addr = net.JoinHostPort(p.Hostname(), port)
	}
	var conn net.Conn
	var err error
	switch p.Scheme {
	case "https":
		conn, err = (&tls.Dialer{NetDialer: d}).DialContext(ctx, "tcp", addr)
	case "http":
		conn, err = d.DialContext(ctx, "tcp", addr)
	default:
		return nil, errors.New("unsupported proxy scheme")
	}
	if err != nil {
		return nil, err
	}
	stop := context.AfterFunc(ctx, func() { conn.Close() })
	defer stop()
	req := &http.Request{Method: http.MethodConnect, URL: &url.URL{Opaque: target}, Host: target, Header: make(http.Header)}
	if p.User != nil {
		pass, _ := p.User.Password()
		req.SetBasicAuth(p.User.Username(), pass)
		req.Header.Set("Proxy-Authorization", req.Header.Get("Authorization"))
		req.Header.Del("Authorization")
	}
	if err := req.Write(conn); err != nil {
		conn.Close()
		return nil, err
	}
	resp, err := http.ReadResponse(bufio.NewReader(conn), req)
	if err != nil {
		conn.Close()
		return nil, err
	}
	if resp.StatusCode != 200 {
		conn.Close()
		return nil, fmt.Errorf("proxy CONNECT: HTTP %d", resp.StatusCode)
	}
	return conn, nil
}
