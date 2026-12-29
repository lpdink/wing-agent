package fleet

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

type testTunnel struct {
	addr   string
	exited chan struct{}
	closed chan struct{}
}

func (t *testTunnel) address() string       { return t.addr }
func (t *testTunnel) done() <-chan struct{} { return t.exited }
func (t *testTunnel) close() error {
	close(t.closed)
	return nil
}

func TestFleetHealthInstanceScopedToLoopbackProbes(t *testing.T) {
	s := New(t.Context(), quietLog)
	defer s.Close()
	for _, tc := range []struct {
		peer, probe string
		want        bool
	}{
		{"127.0.0.1:37713", "1", true},
		{"[::1]:37713", "1", true},
		{"127.0.0.1:37713", "", false},
		{"192.0.2.1:37713", "1", false},
		{"invalid", "1", false},
	} {
		r := httptest.NewRequest(http.MethodGet, "/api/health", nil)
		r.RemoteAddr = tc.peer
		if tc.probe != "" {
			r.Header.Set(probeHeader, tc.probe)
		}
		header := make(http.Header)
		s.SetHealthHeaders(header, r)
		if tc.want {
			if header.Get(instanceHeader) != s.instanceID || header.Get("Cache-Control") != "no-store" {
				t.Errorf("missing probe headers for %s: %v", tc.peer, header)
			}
		} else if len(header) != 0 {
			t.Errorf("unexpected probe headers for %s: %v", tc.peer, header)
		}
	}
}

func TestReconcileRefreshAndLostConnectionIdentity(t *testing.T) {
	var unhealthy atomic.Bool
	var instances atomic.Value
	instances.Store([]string(nil))
	remote := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		for _, id := range instances.Load().([]string) {
			w.Header().Add(instanceHeader, id)
		}
		if r.URL.Path != "/api/health" || r.Header.Get("Authorization") != "" || r.Header.Get(instanceHeader) != "" || unhealthy.Load() {
			w.WriteHeader(503)
			return
		}
		fmt.Fprint(w, `{"service":"wing-gateway","status":"ok","version":"test","commit":null,"uptime":9.25}`)
	}))
	defer remote.Close()
	config := Config{Enabled: true, RemotePort: 32523, ProbeInterval: time.Hour, ConnectTimeout: time.Second}
	s := New(t.Context(), quietLog)
	defer s.Close()
	s.sshConfig = filepath.Join(t.TempDir(), "config")
	writeTestFile(t, s.sshConfig, "Host dev\nHostName dev.example\n")
	opened := make(chan *testTunnel, 16)
	s.open = func(ctx context.Context, _ hostSpec, _ time.Duration) (tunnel, error) {
		link := &testTunnel{strings.TrimPrefix(remote.URL, "http://"), make(chan struct{}), make(chan struct{})}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case opened <- link:
			return link, nil
		}
	}
	s.Reconcile(config)
	refresh := func() *Connection {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
		defer cancel()
		if err := s.Refresh(ctx); err != nil {
			t.Fatal(err)
		}
		_, target := s.Target("dev")
		return target
	}
	first := refresh()
	if first == nil || s.Hosts()[0].Health.Uptime != 9.25 {
		t.Fatal("first probe failed")
	}
	firstTunnel := <-opened
	config.ProbeInterval = time.Minute
	s.Reconcile(config)
	if target := refresh(); target != first {
		t.Fatal("changing only the interval replaced the tunnel")
	}
	writeTestFile(t, s.sshConfig, "Host dev\nHostName moved.example\n")
	second := refresh()
	if second == nil || second == first {
		t.Fatal("changed host did not replace the tunnel")
	}
	select {
	case <-firstTunnel.closed:
	default:
		t.Fatal("reconciliation did not join tunnel cleanup")
	}
	secondTunnel := <-opened
	s.Lost("dev", first)
	if _, target := s.Target("dev"); target != second {
		t.Fatal("stale proxy failure took the replacement offline")
	}
	// Only the latest unambiguous match can hide an alias, even on the same tunnel.
	for _, tc := range []struct {
		ids  []string
		want int
	}{
		{[]string{s.instanceID}, 0},
		{nil, 1},
		{[]string{s.instanceID, "other"}, 1},
		{[]string{s.instanceID}, 0},
		{[]string{"other"}, 1},
		{[]string{s.instanceID}, 0},
	} {
		instances.Store(tc.ids)
		if refresh() != second || len(s.Hosts()) != tc.want {
			t.Fatalf("unexpected route or list for instance headers %v: %+v", tc.ids, s.Hosts())
		}
	}
	unhealthy.Store(true)
	if target := refresh(); target != nil || s.Hosts()[0].Error == nil || s.Hosts()[0].Health != nil {
		t.Fatalf("failed health probe was not reflected in snapshot: %+v", s.Hosts())
	}
	select {
	case <-secondTunnel.closed:
	default:
		t.Fatal("failed health did not retire the tunnel")
	}
	unhealthy.Store(false)
	third := refresh()
	if third == nil || len(s.Hosts()) != 0 {
		t.Fatal("manual refresh did not restore the self alias")
	}
	thirdTunnel := <-opened
	s.Lost("dev", third)
	if hosts := s.Hosts(); len(hosts) != 1 || hosts[0].Status != "offline" || hosts[0].Error == nil {
		t.Fatalf("lost self alias not reported: %+v", hosts)
	}
	instances.Store([]string{"other"})
	if known, target := s.Target("dev"); !known || target != nil || third.Context().Err() == nil {
		t.Fatal("proxy failure left the target available")
	}
	select {
	case <-thirdTunnel.closed:
	case <-time.After(3 * time.Second):
		t.Fatal("proxy failure did not retire the tunnel")
	}
	// A new tunnel can reach another gateway without any SSH config change.
	reconnected := refresh()
	hosts := s.Hosts()
	if reconnected == nil || reconnected == third || len(hosts) != 1 || hosts[0].Alias != "dev" ||
		hosts[0].Status != "online" || hosts[0].Error != nil {
		t.Fatalf("reconnected gateway not visible: %+v", hosts)
	}
	<-opened
	writeTestFile(t, s.sshConfig, "Host dev\nHostName recovered.example\n")
	if target := refresh(); target == nil || target == reconnected || s.Hosts()[0].Error != nil {
		t.Fatal("changed host did not replace the recovered connection")
	}
	recovered := <-opened
	config.Enabled = false
	s.Reconcile(config)
	if known, _ := s.Target("dev"); known || len(s.Hosts()) != 0 {
		t.Fatal("disabling Fleet retained hosts")
	}
	select {
	case <-recovered.closed:
	default:
		t.Fatal("disabling Fleet did not join tunnel cleanup")
	}
}

func TestBackoffEscalation(t *testing.T) {
	for _, tc := range []struct {
		failures int
		interval time.Duration
		want     time.Duration
	}{
		{0, 5 * time.Second, time.Second},
		{5, 5 * time.Second, 5 * time.Second},
		{6, 5 * time.Second, 64 * time.Second},
		{8, 5 * time.Second, 150 * time.Second},
		{6, 100 * time.Millisecond, 3 * time.Second},
		{16, time.Hour, 30 * time.Minute},
	} {
		if got := backoffDelay(tc.failures, tc.interval); got != tc.want {
			t.Errorf("backoffDelay(%d, %s) = %s, want %s", tc.failures, tc.interval, got, tc.want)
		}
	}
}

func TestRejectMalformedOrForeignHealth(t *testing.T) {
	s := New(t.Context(), quietLog)
	defer s.Close()
	for _, body := range []string{
		`{"service":"unrelated","status":"ok","version":"test","commit":null,"uptime":1}`,
		`{"service":"wing-gateway","status":"ok","version":"test","uptime":1}`,
		`{"service":"wing-gateway","status":"ok","version":"test","commit":null,"uptime":1}false`,
	} {
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			fmt.Fprint(w, body)
		}))
		transport := newTransport(time.Second)
		health, err := s.probeHealth(t.Context(), transport, strings.TrimPrefix(server.URL, "http://"), time.Second)
		transport.CloseIdleConnections()
		server.Close()
		if health != nil || err == nil {
			t.Errorf("accepted invalid health report: %s", body)
		}
	}
}
