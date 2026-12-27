package provider

import (
	"bytes"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"sync/atomic"
	"testing"
	"time"
)

func TestMain(m *testing.M) {
	// Fake-upstream tests stay on loopback even if the invoking shell uses a
	// global proxy. Proxy-specific tests override these variables explicitly.
	if err := os.Setenv("no_proxy", "*"); err != nil {
		panic(err)
	}
	os.Exit(m.Run())
}

func isolateProxyEnv(t *testing.T) {
	t.Helper()
	for _, key := range []string{"http_proxy", "https_proxy", "all_proxy", "no_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"} {
		t.Setenv(key, "")
		if err := os.Unsetenv(key); err != nil {
			t.Fatal(err)
		}
	}
}

func TestProxySelection(t *testing.T) {
	isolateProxyEnv(t)
	t.Setenv("http_proxy", "lower.test:3128")
	t.Setenv("HTTP_PROXY", "upper.test:3128")
	t.Setenv("https_proxy", "")
	t.Setenv("all_proxy", "socks5h://fallback.test:1080")
	t.Setenv("no_proxy", "localhost, 10.0.0.0/8, .child.test, domain.test, [::1]:81, https://exact.test")
	proxy, err := proxyForClient()
	if err != nil || proxy == nil {
		t.Fatalf("proxy selection failed: %v", err)
	}
	for _, test := range []struct{ target, want string }{
		{"http://a.test", "http://lower.test:3128"},
		{"https://a.test", "socks5h://fallback.test:1080"},
		{"http://127.0.0.1:80", "http://lower.test:3128"},
		{"https://10.1.2.3", ""},
		{"https://localhost", ""},
		{"http://www.child.test", ""},
		{"http://child.test", "http://lower.test:3128"},
		{"http://domain.test", ""},
		{"http://www.domain.test", ""},
		{"http://nondomain.test", "http://lower.test:3128"},
		{"http://[0:0:0:0:0:0:0:1]:81", ""},
		{"http://[::1]:82", "http://lower.test:3128"},
		{"https://exact.test", ""},
		{"https://www.exact.test", "socks5h://fallback.test:1080"},
		{"http://exact.test", "http://lower.test:3128"},
	} {
		target, err := url.Parse(test.target)
		if err != nil {
			t.Fatal(err)
		}
		got, err := proxy(&http.Request{URL: target})
		var actual string
		if got != nil {
			actual = got.String()
		}
		if err != nil || actual != test.want {
			t.Errorf("%s got %q, expected %q (err=%v)", test.target, actual, test.want, err)
		}
	}
	t.Setenv("HTTPS_PROXY", "https://secure.test:3000")
	if err := os.Unsetenv("https_proxy"); err != nil {
		t.Fatal(err)
	}
	target, _ := url.Parse("https://secure-endpoint.test")
	proxy, err = proxyForClient()
	if err != nil {
		t.Fatal(err)
	}
	if got, err := proxy(&http.Request{URL: target}); err != nil || got == nil || got.String() != "https://secure.test:3000" {
		t.Fatalf("uppercase HTTPS override returned %v (err=%v)", got, err)
	}
	t.Setenv("no_proxy", "localhost,*,example.com")
	if proxy, err := proxyForClient(); proxy != nil || err != nil {
		t.Fatalf("wildcard should disable proxies: %v", err)
	}
}

func TestProviderUsesAllProxyForLoopback(t *testing.T) {
	for _, protocol := range []Protocol{OpenAI, Anthropic} {
		t.Run(string(protocol), func(t *testing.T) {
			isolateProxyEnv(t)
			var direct atomic.Int32
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				direct.Add(1)
				http.Error(w, "unexpected direct request", http.StatusBadRequest)
			}))
			defer upstream.Close()
			listener, err := net.ListenTCP("tcp4", &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1)})
			if err != nil {
				t.Fatal(err)
			}
			defer listener.Close()
			listener.SetDeadline(time.Now().Add(2 * time.Second))
			greetings := make(chan []byte, 1)
			go func() {
				conn, err := listener.AcceptTCP()
				if err != nil {
					greetings <- nil
					return
				}
				defer conn.Close()
				conn.SetDeadline(time.Now().Add(2 * time.Second))
				var greeting [3]byte
				if _, err := io.ReadFull(conn, greeting[:]); err != nil {
					greetings <- nil
					return
				}
				greetings <- greeting[:]
				conn.Write([]byte{5, 255})
			}()
			t.Setenv("all_proxy", "socks5://"+listener.Addr().String())
			client, err := New(Config{Protocol: protocol, BaseURL: upstream.URL, TimeoutTotal: 2 * time.Second})
			if err != nil {
				t.Fatal(err)
			}
			defer client.Close()
			result, err := client.Generate(t.Context(), Call{Model: "fake"}, nil)
			if err == nil || ErrorClass(err) != "connect" || result.Final || direct.Load() != 0 {
				t.Fatalf("result %+v direct=%d error=%v", result, direct.Load(), err)
			}
			if greeting := <-greetings; !bytes.Equal(greeting, []byte{5, 1, 0}) {
				t.Fatalf("proxy got greeting %v", greeting)
			}
		})
	}
}

func TestProxySourcePrecedence(t *testing.T) {
	for _, test := range []struct {
		name        string
		environment []string
		readsSystem bool
		http, https string
	}{
		{"empty environment", nil, true, "http://system.test:3128", "http://secure.test:3129"},
		{"HTTP environment replaces system set", []string{"HTTP_PROXY=http://env.test:8080"}, false, "http://env.test:8080", ""},
		{"no proxy entry alone", []string{"NO_PROXY=internal.test"}, false, "", ""},
		{"other scheme entry alone", []string{"FTP_PROXY=ftp://env.test"}, false, "", ""},
		{"lowercase replaces uppercase", []string{"HTTP_PROXY=http://upper.test", "http_proxy=http://lower.test"}, false, "http://lower.test", ""},
		{"empty lowercase removes uppercase", []string{"HTTP_PROXY=http://upper.test", "http_proxy="}, true, "http://system.test:3128", "http://secure.test:3129"},
		{"empty lowercase no proxy removes uppercase", []string{"NO_PROXY=*", "no_proxy="}, true, "http://system.test:3128", "http://secure.test:3129"},
		{"lowercase suffix overrides in CGI", []string{"HTTP_PROXY=http://upper.test", "Http_proxy=http://lower.test", "REQUEST_METHOD=GET"}, false, "http://lower.test", ""},
		{"CGI drops uppercase proxy", []string{"HTTP_PROXY=http://injected.test", "REQUEST_METHOD=GET"}, true, "http://system.test:3128", "http://secure.test:3129"},
	} {
		t.Run(test.name, func(t *testing.T) {
			reads := 0
			proxy, err := proxyFromSources(test.environment, func() (map[string]string, error) {
				reads++
				return map[string]string{"http": "http://system.test:3128", "https": "http://secure.test:3129"}, nil
			})
			if err != nil || (reads == 1) != test.readsSystem {
				t.Fatalf("system reads=%d, err=%v", reads, err)
			}
			for scheme, expected := range map[string]string{"http": test.http, "https": test.https} {
				var actual string
				if proxy != nil {
					chosen, err := proxy(&http.Request{URL: &url.URL{Scheme: scheme, Host: "model.test"}})
					if err != nil {
						t.Fatal(err)
					}
					if chosen != nil {
						actual = chosen.String()
					}
				}
				if actual != expected {
					t.Errorf("%s proxy=%q, want %q", scheme, actual, expected)
				}
			}
		})
	}
}

func TestInvalidProxyReloadKeepsOriginalPool(t *testing.T) {
	isolateProxyEnv(t)
	t.Setenv("no_proxy", "127.0.0.1")
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		fmt.Fprint(w, `{"choices":[{"message":{"content":"original"}}]}`)
	}))
	defer upstream.Close()
	cfg := Config{Name: "model", BaseURL: upstream.URL}
	pool, err := NewPool([]Config{cfg})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	for _, proxy := range []string{"http://[", "unsupported://127.0.0.1"} {
		t.Setenv("http_proxy", proxy)
		if count, err := pool.Reset([]Config{cfg}); err == nil || count != 0 {
			t.Fatalf("accepted %q: count=%d err=%v", proxy, count, err)
		} else if failure, ok := errors.AsType[*ConfigError](err); !ok || failure.Name != cfg.Name || failure.Kind != "proxy_configuration" {
			t.Fatalf("unclassified proxy failure: %v", err)
		}
	}
	result, err := pool.Generate(t.Context(), cfg.Name, Call{}, nil)
	if err != nil || !result.Final || len(result.Blocks) != 1 || result.Blocks[0].Text != "original" {
		t.Fatalf("original client unavailable: %+v err=%v", result, err)
	}
}
