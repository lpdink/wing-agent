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

// proxyForClient snapshots the proxy configuration at client creation.
func proxyForClient() (func(*http.Request) (*url.URL, error), error) {
	return proxyFromSources(os.Environ(), systemProxySettings)
}

func proxyFromSources(environ []string, system func() (map[string]string, error)) (func(*http.Request) (*url.URL, error), error) {
	// Any explicit proxy environment takes precedence over the entire system
	// set. Mixing sources could send traffic to an unintended proxy.
	settings := environmentProxySettings(environ)
	if len(settings) == 0 {
		var err error
		settings, err = system()
		if err != nil {
			return nil, err
		}
	}
	var exclusions []proxyExclusion
	for _, item := range strings.Split(settings["no"], ",") {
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
		raw := settings[scheme]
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

func environmentProxySettings(environ []string) map[string]string {
	settings := make(map[string]string)
	overrides := make(map[string]string)
	cgi := false
	for _, item := range environ {
		name, value, _ := strings.Cut(item, "=")
		if name == "REQUEST_METHOD" {
			cgi = true
		}
		scheme, ok := strings.CutSuffix(strings.ToLower(name), "_proxy")
		if !ok {
			continue
		}
		if strings.HasSuffix(name, "_proxy") {
			overrides[scheme] = value
		} else if value != "" {
			settings[scheme] = value
		}
	}
	// CGI can populate HTTP_PROXY from an untrusted request header.
	if cgi {
		delete(settings, "http")
	}
	for scheme, value := range overrides {
		if value == "" {
			delete(settings, scheme)
		} else {
			settings[scheme] = value
		}
	}
	return settings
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
