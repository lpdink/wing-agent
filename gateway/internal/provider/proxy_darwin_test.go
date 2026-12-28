package provider

import (
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"reflect"
	"sync/atomic"
	"testing"
)

func TestParseSystemProxySettings(t *testing.T) {
	for _, test := range []struct {
		name   string
		output string
		want   map[string]string
	}{
		{"manual proxy settings", `<dictionary> {
  ExceptionsList : <array> {
    0 : *.local
    1 : 127.0.0.1
  }
  ExcludeSimpleHostnames : 1
  HTTPEnable : 1
  HTTPPort : 3128
  HTTPProxy : system.test
  HTTPSEnable : 1
  HTTPSProxy : ::1
  ProxyAutoConfigEnable : 1
  ProxyAutoConfigURLString : http://pac.test/proxy.pac
  SOCKSEnable : 1
  SOCKSPort : 1080
  SOCKSProxy : socks.test
  __SCOPED__ : <dictionary> {
    en0 : <dictionary> {
      HTTPEnable : 1
      HTTPPort : 8080
      HTTPProxy : interface.test
    }
  }
}`, map[string]string{"http": "http://system.test:3128", "https": "http://[::1]"}},
		{"disabled proxy", `<dictionary> {
  HTTPEnable : 0
  HTTPPort : 3128
  HTTPProxy : disabled.test
  HTTPSEnable : 1
  HTTPSProxy : default-port.test
}`, map[string]string{"https": "http://default-port.test"}},
		{"empty dictionary", "<dictionary> {\n}\n", map[string]string{}},
		{"no configuration", "No proxy configuration available\n", nil},
	} {
		t.Run(test.name, func(t *testing.T) {
			got, err := parseSystemProxySettings([]byte(test.output))
			if err != nil || !reflect.DeepEqual(got, test.want) {
				t.Fatalf("parsed %v want %v error=%v", got, test.want, err)
			}
		})
	}
	for _, malformed := range []string{"unexpected output", "<dictionary> {\n  HTTPEnable : 1\n"} {
		if _, err := parseSystemProxySettings([]byte(malformed)); err == nil {
			t.Errorf("accepted invalid output %q", malformed)
		}
	}
}

func TestMacOSProxyRoutesProviderRequests(t *testing.T) {
	for _, protocol := range []Protocol{OpenAI, Anthropic} {
		t.Run(string(protocol), func(t *testing.T) {
			var direct, proxied, connects atomic.Int32
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				direct.Add(1)
				w.WriteHeader(http.StatusBadRequest)
			}))
			defer upstream.Close()
			target, err := url.Parse(upstream.URL)
			if err != nil {
				t.Fatal(err)
			}
			proxy := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Host != target.Host {
					t.Errorf("proxy target %q want %q", r.URL.Host, target.Host)
				}
				if r.Method == http.MethodConnect {
					connects.Add(1)
					w.WriteHeader(http.StatusForbidden)
					return
				}
				proxied.Add(1)
				if protocol == Anthropic {
					fmt.Fprint(w, "data: {\"type\":\"message_stop\"}\n\n")
				} else {
					fmt.Fprint(w, "data: [DONE]\n\n")
				}
			}))
			defer proxy.Close()
			proxyURL, err := url.Parse(proxy.URL)
			if err != nil {
				t.Fatal(err)
			}
			host, port, err := net.SplitHostPort(proxyURL.Host)
			if err != nil {
				t.Fatal(err)
			}
			sample := fmt.Sprintf(`<dictionary> {
  ExceptionsList : <array> {
    0 : 127.0.0.1
  }
  HTTPEnable : 1
  HTTPPort : %s
  HTTPProxy : %s
  HTTPSEnable : 1
  HTTPSPort : %s
  HTTPSProxy : %s
}`, port, host, port, host)
			chooseProxy, err := proxyFromSources(nil, func() (map[string]string, error) {
				return parseSystemProxySettings([]byte(sample))
			})
			if err != nil {
				t.Fatal(err)
			}
			for _, scheme := range []string{"http", "https"} {
				target.Scheme = scheme
				client, err := New(Config{Protocol: protocol, BaseURL: target.String()})
				if err != nil {
					t.Fatal(err)
				}
				t.Cleanup(client.Close)
				client.client.Transport.(*http.Transport).Proxy = chooseProxy
				result, err := client.Generate(t.Context(), Call{Model: "test", Stream: true}, nil)
				if scheme == "http" && (err != nil || !result.Final) || scheme == "https" && (err == nil || result.Final) {
					t.Fatalf("%s result=%+v, err=%v", scheme, result, err)
				}
			}
			if direct.Load() != 0 || proxied.Load() != 1 || connects.Load() != 1 {
				t.Errorf("direct=%d proxy=%d CONNECT=%d", direct.Load(), proxied.Load(), connects.Load())
			}
		})
	}
}
