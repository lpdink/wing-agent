// Package fleet discovers and supervises the gateway's SSH peers.
package fleet

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"maps"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"time"
)

const (
	probeHeader    = "X-Wing-Fleet-Probe"
	instanceHeader = "X-Wing-Gateway-Instance"

	failureStreak = 6
	maxFailures   = 16
)

var errDisconnected = errors.New("SSH tunnel disconnected")

type Health struct {
	Version string  `json:"version"`
	Commit  *string `json:"commit"`
	Uptime  float64 `json:"uptime"`
	self    bool
}

type Host struct {
	Alias     string   `json:"alias"`
	Hostname  *string  `json:"hostname"`
	User      *string  `json:"user"`
	Status    string   `json:"status"`
	Health    *Health  `json:"health"`
	LastProbe *float64 `json:"last_probe"`
	Error     *string  `json:"error"`
}

type Connection struct {
	Address   string
	APIKey    string
	Timeout   time.Duration
	Transport *http.Transport
	ctx       context.Context
	cancel    context.CancelFunc
}

func (c *Connection) Context() context.Context { return c.ctx }

type host struct {
	spec       hostSpec
	timeout    time.Duration
	interval   time.Duration
	snapshot   Host
	connection *Connection
	requested  chan struct{}
	probe      chan struct{}
	retiring   chan struct{}
	cancel     context.CancelFunc
	done       chan struct{}
}

func (h *host) completeRetiringProbe() {
	if h.retiring != nil {
		close(h.retiring)
		h.retiring = nil
	}
}

func (h *host) completeProbe() {
	h.completeRetiringProbe()
	if h.probe != nil {
		close(h.probe)
		h.probe = nil
	}
}

func (h *host) requestProbe() {
	select {
	case h.requested <- struct{}{}:
	default:
	}
}

func (h *host) setOffline(detail string) {
	// Existing waiters join cleanup. Refreshes after publication need a new probe.
	if h.snapshot.Status != "offline" {
		// The sole watcher clears retiring before leaving offline for the next dial.
		h.retiring, h.probe = h.probe, nil
	}
	now := probeTime()
	h.snapshot.Status, h.snapshot.Health = "offline", nil
	h.snapshot.LastProbe, h.snapshot.Error = &now, &detail
}

func probeTime() float64 { return float64(time.Now().UnixNano()) / float64(time.Second) }

type Supervisor struct {
	instanceID string
	ctx        context.Context
	config     Config
	log        *slog.Logger
	sshConfig  string
	open       func(context.Context, hostSpec, time.Duration) (tunnel, error)

	// Reconciliation orders config snapshots and joins retired hosts without blocking readers.
	reconcile sync.Mutex
	mu        sync.Mutex
	hosts     map[string]*host
	closed    bool
}

func New(ctx context.Context, log *slog.Logger) *Supervisor {
	home, err := os.UserHomeDir()
	if err != nil {
		log.Warn("Could not locate user SSH config", "error", err)
	}
	var filename string
	if home != "" {
		filename = filepath.Join(home, ".ssh", "config")
	}
	return &Supervisor{instanceID: rand.Text(), ctx: ctx, log: log, sshConfig: filename, open: openSSH}
}

// SetHealthHeaders identifies this gateway only for Fleet probes arriving over loopback.
func (s *Supervisor) SetHealthHeaders(header http.Header, r *http.Request) {
	if r.Header.Get(probeHeader) != "1" {
		return
	}
	peer, _, _ := net.SplitHostPort(r.RemoteAddr)
	if !net.ParseIP(peer).IsLoopback() {
		return
	}
	header.Set("Cache-Control", "no-store")
	header.Set(instanceHeader, s.instanceID)
}

func (s *Supervisor) Reconcile(config Config) {
	s.reconcile.Lock()
	defer s.reconcile.Unlock()
	if s.closed {
		return
	}
	s.config = config
	s.discover()
}

// discover runs under reconcile so a refresh cannot reapply an older config.
func (s *Supervisor) discover() {
	var specs map[string]hostSpec
	if s.config.Enabled && s.sshConfig != "" {
		specs = discoverHosts(s.sshConfig, s.config, s.log)
	}
	s.setHosts(specs, s.config.ProbeInterval, s.config.ConnectTimeout)
}

func (s *Supervisor) Close() {
	s.reconcile.Lock()
	defer s.reconcile.Unlock()
	s.closed = true
	s.config = Config{}
	s.setHosts(nil, 0, 0)
}

func (s *Supervisor) setHosts(specs map[string]hostSpec, interval, timeout time.Duration) {
	s.mu.Lock()
	wanted := make(map[string]*host, len(specs))
	for alias, spec := range specs {
		h := s.hosts[alias]
		if h != nil && h.spec == spec && h.timeout == timeout {
			if h.interval != interval {
				h.interval = interval
				h.requestProbe()
			}
			wanted[alias] = h
			continue
		}
		ctx, cancel := context.WithCancel(s.ctx)
		h = &host{spec: spec, interval: interval, timeout: timeout,
			snapshot:  Host{Alias: alias, Hostname: &spec.hostname, Status: "unknown"},
			requested: make(chan struct{}, 1), done: make(chan struct{}), cancel: cancel}
		if spec.hasUser {
			h.snapshot.User = &spec.user
		}
		wanted[alias] = h
		go s.watch(ctx, h)
	}
	var retired []<-chan struct{}
	for alias, h := range s.hosts {
		if wanted[alias] != h {
			h.cancel()
			h.completeProbe()
			retired = append(retired, h.done)
		}
	}
	s.hosts = wanted
	s.mu.Unlock()
	for _, done := range retired {
		<-done
	}
}

func (s *Supervisor) Hosts() []Host {
	s.mu.Lock()
	defer s.mu.Unlock()
	hosts := make([]Host, 0, len(s.hosts))
	for _, alias := range slices.Sorted(maps.Keys(s.hosts)) {
		snapshot := s.hosts[alias].snapshot
		// Keep the tunnel routable. Losing health makes the alias visible again.
		if snapshot.Status == "online" && snapshot.Health != nil && snapshot.Health.self {
			continue
		}
		hosts = append(hosts, snapshot)
	}
	return hosts
}

func (s *Supervisor) Target(alias string) (known bool, connection *Connection) {
	s.mu.Lock()
	defer s.mu.Unlock()
	h := s.hosts[alias]
	if h == nil {
		return false, nil
	}
	if h.snapshot.Status != "online" || h.connection.ctx.Err() != nil {
		return true, nil
	}
	return true, h.connection
}

func (s *Supervisor) Lost(alias string, connection *Connection) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if h := s.hosts[alias]; h != nil && h.connection == connection && h.snapshot.Status == "online" {
		h.setOffline("Could not reach the remote Gateway through SSH")
		connection.cancel()
	}
}

func (s *Supervisor) Refresh(ctx context.Context) error {
	s.reconcile.Lock()
	if s.closed {
		s.reconcile.Unlock()
		return errDisconnected
	}
	s.discover()
	s.mu.Lock()
	pending := make([]<-chan struct{}, 0, len(s.hosts))
	for _, h := range s.hosts {
		if h.probe == nil {
			h.probe = make(chan struct{})
			h.requestProbe()
		}
		pending = append(pending, h.probe)
	}
	s.mu.Unlock()
	s.reconcile.Unlock()
	for _, ready := range pending {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-s.ctx.Done():
			return s.ctx.Err()
		case <-ready:
		}
	}
	return nil
}

func backoffCap(failures int, interval time.Duration) time.Duration {
	if failures >= failureStreak {
		return min(interval, time.Minute) * 30
	}
	return min(time.Minute, interval)
}

func backoffDelay(failures int, interval time.Duration) time.Duration {
	return min(time.Second<<failures, backoffCap(failures, interval))
}

func (s *Supervisor) watch(ctx context.Context, h *host) {
	defer close(h.done)
	defer func() {
		s.mu.Lock()
		h.completeProbe()
		s.mu.Unlock()
	}()
	failures, reported := 0, ""
	for ctx.Err() == nil {
		s.mu.Lock()
		h.snapshot.Status, h.snapshot.Error = "connecting", nil
		startedInterval := h.interval
		consumeProbeRequest(h.requested)
		s.mu.Unlock()
		link, err := s.open(ctx, h.spec, h.timeout)
		if err == nil {
			var healthy bool
			healthy, err = s.watchTunnel(ctx, h, link)
			if healthy {
				failures, reported = 0, ""
			}
		}
		if ctx.Err() != nil {
			return
		}
		detail := strings.Join(strings.Fields(err.Error()), " ")
		if errors.Is(err, context.DeadlineExceeded) {
			detail = "Timed out connecting to the SSH host or Gateway"
		}
		s.mu.Lock()
		h.setOffline(detail)
		interval := h.interval
		if h.probe != nil {
			// The canceled tunnel may have consumed the wakeup before exiting.
			h.requestProbe()
		} else if interval == startedInterval {
			consumeProbeRequest(h.requested)
		}
		h.completeRetiringProbe()
		s.mu.Unlock()
		if detail != reported {
			s.log.Debug("Fleet host could not connect", "alias", h.spec.alias, "error", detail)
			reported = detail
		}
		if failures == failureStreak {
			s.log.Warn("Fleet host still unreachable", "alias", h.spec.alias, "failures", failures,
				"max_backoff", backoffCap(failures, interval), "error", detail)
		}
		timer := time.NewTimer(backoffDelay(failures, interval))
		select {
		case <-ctx.Done():
		case <-h.requested:
		case <-timer.C:
		}
		timer.Stop()
		failures = min(failures+1, maxFailures)
	}
}

func consumeProbeRequest(requested <-chan struct{}) {
	select {
	case <-requested:
	default:
	}
}

func newTransport(timeout time.Duration) *http.Transport {
	dialer := net.Dialer{Timeout: timeout}
	return &http.Transport{DialContext: dialer.DialContext, DisableCompression: true,
		MaxIdleConnsPerHost: 20, IdleConnTimeout: 5 * time.Second}
}

func (s *Supervisor) watchTunnel(ctx context.Context, h *host, link tunnel) (healthy bool, err error) {
	ctx, cancel := context.WithCancel(ctx)
	connection := &Connection{Address: link.address(), APIKey: h.spec.override.APIKey,
		Timeout: h.timeout, Transport: newTransport(h.timeout), ctx: ctx, cancel: cancel}
	probe := newTransport(h.timeout)
	defer func() {
		s.mu.Lock()
		h.connection = nil
		if h.snapshot.Status == "online" {
			detail := "SSH tunnel stopped"
			if err != nil {
				detail = strings.Join(strings.Fields(err.Error()), " ")
			}
			h.setOffline(detail)
		}
		s.mu.Unlock()
		cancel()
		connection.Transport.CloseIdleConnections()
		probe.CloseIdleConnections()
		if err := link.close(); err != nil {
			s.log.Error("Fleet SSH tunnel cleanup failed", "alias", h.spec.alias, "error", err)
		}
	}()
	for {
		consumeProbeRequest(h.requested)
		health, err := s.probeHealth(ctx, probe, connection.Address, h.timeout)
		select {
		case <-link.done():
			return healthy, errDisconnected
		default:
		}
		if ctx.Err() != nil {
			return healthy, errDisconnected
		}
		if err != nil {
			return healthy, err
		}
		now := probeTime()
		s.mu.Lock()
		if ctx.Err() != nil {
			s.mu.Unlock()
			return healthy, errDisconnected
		}
		h.connection = connection
		h.snapshot.Status, h.snapshot.Health = "online", health
		h.snapshot.LastProbe, h.snapshot.Error = &now, nil
		consumeProbeRequest(h.requested)
		h.completeProbe()
		interval := h.interval
		s.mu.Unlock()
		healthy = true
		timer := time.NewTimer(interval)
		select {
		case <-ctx.Done():
			timer.Stop()
			return healthy, errDisconnected
		case <-link.done():
			timer.Stop()
			return healthy, errDisconnected
		case <-h.requested:
		case <-timer.C:
		}
		timer.Stop()
	}
}

func (s *Supervisor) probeHealth(ctx context.Context, transport *http.Transport, address string, timeout time.Duration) (*Health, error) {
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, "http://"+address+"/api/health", nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set(probeHeader, "1")
	response, err := transport.RoundTrip(req)
	if err != nil {
		return nil, err
	}
	defer response.Body.Close()
	if response.StatusCode < 200 || response.StatusCode >= 300 {
		return nil, fmt.Errorf("gateway health returned HTTP %d", response.StatusCode)
	}
	var data struct {
		Service string          `json:"service"`
		Status  string          `json:"status"`
		Version *string         `json:"version"`
		Commit  json.RawMessage `json:"commit"`
		Uptime  *float64        `json:"uptime"`
	}
	body, err := io.ReadAll(response.Body)
	if err != nil {
		return nil, err
	}
	if err := json.Unmarshal(body, &data); err != nil {
		return nil, fmt.Errorf("invalid remote Gateway health: %w", err)
	}
	if data.Service != "wing-gateway" || data.Status != "ok" {
		return nil, errors.New("SSH forwarded port did not report Gateway health")
	}
	var commit *string
	if data.Version == nil || data.Uptime == nil || json.Unmarshal(data.Commit, &commit) != nil {
		return nil, errors.New("invalid remote Gateway health fields")
	}
	ids := response.Header.Values(instanceHeader)
	self := len(ids) == 1 && ids[0] == s.instanceID
	return &Health{Version: *data.Version, Commit: commit, Uptime: *data.Uptime, self: self}, nil
}
