package provider

import (
	"bufio"
	"bytes"
	"context"
	"fmt"
	"net"
	"net/netip"
	"os/exec"
	"strconv"
	"strings"
	"time"
)

func systemProxySettings() (map[string]string, error) {
	// scutil reads the SystemConfiguration dynamic store and is available in
	// macOS builds with and without cgo.
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	output, err := exec.CommandContext(ctx, "/usr/sbin/scutil", "--proxy").Output()
	if err != nil {
		return nil, fmt.Errorf("read macOS system proxy settings: %w", err)
	}
	return parseSystemProxySettings(output)
}

func parseSystemProxySettings(output []byte) (map[string]string, error) {
	if string(bytes.TrimSpace(output)) == "No proxy configuration available" {
		return nil, nil
	}
	lines := bufio.NewScanner(bytes.NewReader(output))
	if !lines.Scan() || strings.TrimSpace(lines.Text()) != "<dictionary> {" {
		return nil, fmt.Errorf("invalid macOS system proxy output")
	}
	fields := make(map[string]string)
	depth := 1
	for depth > 0 && lines.Scan() {
		line := strings.TrimSpace(lines.Text())
		if line == "}" {
			depth--
			continue
		}
		key, value, ok := strings.Cut(line, " : ")
		if !ok {
			continue
		}
		if depth == 1 {
			fields[key] = value
		}
		if value == "<dictionary> {" || value == "<array> {" {
			depth++
		}
	}
	if err := lines.Err(); err != nil {
		return nil, fmt.Errorf("read macOS system proxy output: %w", err)
	}
	if depth != 0 {
		return nil, fmt.Errorf("incomplete macOS system proxy output")
	}
	settings := make(map[string]string)
	// HTTPX takes HTTP/HTTPS proxy addresses from urllib's system mapping.
	// Both schemes use an HTTP proxy, with CONNECT for HTTPS destinations.
	for _, key := range []string{"HTTP", "HTTPS"} {
		enabled, _ := strconv.ParseInt(fields[key+"Enable"], 10, 32)
		host := fields[key+"Proxy"]
		if enabled == 0 || host == "" {
			continue
		}
		address := strings.Trim(host, "[]")
		if port := fields[key+"Port"]; port != "" {
			host = net.JoinHostPort(address, port)
		} else if ip, err := netip.ParseAddr(address); err == nil && ip.Is6() {
			host = "[" + address + "]"
		}
		settings[strings.ToLower(key)] = "http://" + host
	}
	return settings, nil
}
