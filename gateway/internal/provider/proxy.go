package provider

import (
	"fmt"
	"net/http"
	"net/netip"
	"net/url"
	"os"
	"strings"
)

type proxyExclusion struct {
	scheme     string
	host       string
	port       string
	prefix     netip.Prefix
	matchRoot  bool
	matchChild bool
}

// proxyFromEnvironment snapshots the proxy configuration for a provider. An
// explicitly configured proxy is also used for loopback unless NO_PROXY says
// otherwise. The standard library's ProxyFromEnvironment omits both cases.
func proxyFromEnvironment() (func(*http.Request) (*url.URL, error), error) {
	env := make(map[string]string, 4)
	selected := func(key string) bool {
		return key == "http_proxy" || key == "https_proxy" || key == "all_proxy" || key == "no_proxy"
	}
	for _, item := range os.Environ() {
		key, value, _ := strings.Cut(item, "=")
		if key = strings.ToLower(key); selected(key) && value != "" {
			env[key] = value
		}
	}
	if _, cgi := os.LookupEnv("REQUEST_METHOD"); cgi {
		delete(env, "http_proxy")
	}
	for _, key := range []string{"http_proxy", "https_proxy", "all_proxy", "no_proxy"} {
		if value, set := os.LookupEnv(key); set {
			env[key] = value
		}
	}
	var exclusions []proxyExclusion
	for _, item := range strings.Split(env["no_proxy"], ",") {
		item = strings.TrimSpace(item)
		if item == "*" {
			return nil, nil
		}
		if item != "" {
			if exclusion, ok := parseProxyExclusion(item); ok {
				exclusions = append(exclusions, exclusion)
			}
		}
	}
	proxies := make(map[string]*url.URL, 3)
	for _, scheme := range []string{"http", "https", "all"} {
		raw := env[scheme+"_proxy"]
		if raw == "" {
			continue
		}
		if !strings.Contains(raw, "://") {
			raw = "http://" + raw
		}
		proxy, err := url.Parse(raw)
		if err != nil || proxy.Hostname() == "" {
			return nil, fmt.Errorf("invalid %s proxy URL", scheme)
		}
		switch proxy.Scheme {
		case "http", "https", "socks5", "socks5h":
			proxies[scheme] = proxy
		default:
			return nil, fmt.Errorf("unsupported %s proxy scheme %q", scheme, proxy.Scheme)
		}
	}
	if len(proxies) == 0 {
		return nil, nil
	}
	return func(req *http.Request) (*url.URL, error) {
		for _, match := range exclusions {
			if match.matches(req.URL) {
				return nil, nil
			}
		}
		proxy := proxies[req.URL.Scheme]
		if proxy == nil {
			proxy = proxies["all"]
		}
		return proxy, nil
	}, nil
}

func parseProxyExclusion(item string) (proxyExclusion, bool) {
	if prefix, err := netip.ParsePrefix(item); err == nil {
		return proxyExclusion{prefix: prefix}, true
	}
	if address, err := netip.ParseAddr(strings.Trim(item, "[]")); err == nil {
		return proxyExclusion{host: address.String(), matchRoot: true}, true
	}
	explicitScheme := strings.Contains(item, "://")
	if !explicitScheme {
		item = "all://" + item
	}
	target, err := url.Parse(item)
	if err != nil {
		return proxyExclusion{}, false
	}
	rule := proxyExclusion{scheme: target.Scheme, port: target.Port(), matchRoot: true}
	if rule.scheme == "all" {
		rule.scheme = ""
	}
	host := strings.ToLower(target.Hostname())
	if address, err := netip.ParseAddr(host); err == nil {
		rule.host = address.String()
		return rule, true
	}
	switch {
	case host == "*":
		return rule, true
	case strings.HasPrefix(host, "*."), strings.HasPrefix(host, "."):
		rule.matchRoot = false
		rule.matchChild = true
	case strings.HasPrefix(host, "*"), !explicitScheme && host != "localhost":
		rule.matchChild = true
	}
	rule.host = strings.TrimLeft(host, "*.")
	return rule, rule.host != "" || explicitScheme
}

func (r proxyExclusion) matches(target *url.URL) bool {
	host := strings.ToLower(target.Hostname())
	if address, err := netip.ParseAddr(host); err == nil {
		if r.prefix.IsValid() {
			return r.prefix.Contains(address)
		}
		host = address.String()
	}
	if r.prefix.IsValid() || r.scheme != "" && target.Scheme != r.scheme || r.port != "" && target.Port() != r.port {
		return false
	}
	return r.host == "" || r.matchRoot && host == r.host || r.matchChild && strings.HasSuffix(host, "."+r.host)
}
