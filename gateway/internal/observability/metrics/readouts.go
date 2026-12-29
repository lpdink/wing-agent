package metrics

import (
	"errors"
	"os"
	"path/filepath"
	runtimemetrics "runtime/metrics"
	"slices"
	"time"
	"unicode/utf8"
)

type SessionReadout struct {
	Idle, Working, Waiting int
	AsksOpen               int
}

// WebSocketReadout is one transport snapshot. The counters are cumulative
// since process start and remain owned by the transport.
type WebSocketReadout struct {
	Clients, BacklogBytes, MaxBacklogBytes           int64
	OutboundBytes, OutboundFrames, EventsChunked     int64
	RecycledBacklog, RecycledTimeout, RecycledFailed int64
}

type WakeDeliveryReadout struct {
	Delivered, Failed uint64
}

type WakeReadout struct {
	Session, Timer                                  WakeDeliveryReadout
	Held, CyclesRejected, DispatchFailed, WriteLost uint64
}

// Sources supplies the state owned by other gateway packages. Each optional
// reader is invoked once per scrape and must provide its own race-free snapshot.
// An error omits its samples and increments each affected collector's counter.
type Sources struct {
	SetupMode       bool
	DBReady         bool
	WebSockets      func() (WebSocketReadout, error)
	Wake            func() WakeReadout
	RemoteToolHosts func() (int, error)
	Terminals       func() (int, error)
	Sessions        func() (SessionReadout, error)
	Providers       func() (map[string]int, error)
	Subscribers     func() (int, error)
}

// Render exposes Prometheus text 0.0.4. Scrape authorization and the metrics
// enabled switch are enforced by the HTTP boundary before invoking this method.
func (r *Registry) Render(sources Sources) string {
	return r.renderWithRSS(sources, currentRSSBytes)
}

func (r *Registry) renderWithRSS(sources Sources, readRSS func() (uint64, bool)) string {
	started := time.Now()
	live := make(map[Metric][]reading)
	put := func(metric Metric, value float64, labels ...string) {
		live[metric] = append(live[metric], reading{labels: labels, value: value})
	}
	failed := func(names ...Metric) {
		r.mu.Lock()
		defer r.mu.Unlock()
		for _, name := range names {
			r.incrementInternal(MetricsCollectorErrors, string(name))
		}
	}
	put(ProcessStartTime, float64(r.options.StartedAt.UnixMicro())/1e6)
	put(GatewayUptime, max(0, time.Since(r.options.StartedAt).Seconds()))
	put(SetupMode, boolValue(sources.SetupMode))
	put(DBReady, boolValue(sources.DBReady))
	if size, ok, err := databaseSize(r.options.DBPath); err != nil {
		failed(DBSize)
	} else if ok {
		put(DBSize, float64(size))
	}
	for _, scalar := range []struct {
		metric Metric
		read   func() (int, error)
	}{
		{RemoteToolHosts, sources.RemoteToolHosts}, {Terminals, sources.Terminals},
		{EventBusSubscribers, sources.Subscribers},
	} {
		if scalar.read == nil {
			continue
		}
		if count, err := scalar.read(); err == nil {
			put(scalar.metric, float64(count))
		} else {
			failed(scalar.metric)
		}
	}
	if sources.WebSockets != nil {
		if ws, err := sources.WebSockets(); err != nil {
			failed(WSClients, WSBacklog, WSBacklogMax, WSOutboundBytes, WSOutboundFrames, WSEventsChunked, WSClientsRecycled)
		} else {
			collectWebSockets(ws, put)
		}
	}
	if sources.Wake != nil {
		collectWake(sources.Wake(), put)
	}
	if !sources.SetupMode && sources.Sessions != nil {
		sessions, err := sources.Sessions()
		if err != nil {
			failed(SessionsLive, AsksOpen)
		} else {
			put(SessionsLive, float64(sessions.Idle), "idle")
			put(SessionsLive, float64(sessions.Working), "working")
			put(SessionsLive, float64(sessions.Waiting), "waiting")
			put(AsksOpen, float64(sessions.AsksOpen))
		}
	}
	if sources.Providers != nil {
		values, err := sources.Providers()
		if err != nil || !r.collectProviders(values, put) {
			failed(ProviderInflight)
		}
	}
	collectRuntime(runtimemetrics.Read, put, failed)
	if rss, ok := readRSS(); ok {
		put(ProcessRSS, float64(rss))
	} else {
		failed(ProcessRSS)
	}
	for metric, value := range systemReadings(r.options.Home) {
		if metric == HostLoad {
			for i, period := range []string{"1m", "5m", "15m"} {
				put(metric, value[i], period)
			}
		} else {
			put(metric, value[0])
		}
	}
	r.mu.Lock()
	put(EventLoopLag, r.lag.Seconds())
	put(EventLoopLagMax, r.maxLag.Seconds())
	r.maxLag = 0
	r.mu.Unlock()
	body := render(r.snapshots(live, sources.Wake != nil))
	r.Set(ScrapeDuration, time.Since(started).Seconds())
	return body
}

func collectWebSockets(ws WebSocketReadout, put func(Metric, float64, ...string)) {
	put(WSClients, float64(ws.Clients))
	put(WSBacklog, float64(ws.BacklogBytes))
	put(WSBacklogMax, float64(ws.MaxBacklogBytes))
	put(WSOutboundBytes, float64(ws.OutboundBytes))
	put(WSOutboundFrames, float64(ws.OutboundFrames))
	put(WSEventsChunked, float64(ws.EventsChunked))
	for _, recycled := range []struct {
		reason string
		count  int64
	}{
		{"backlog_exceeded", ws.RecycledBacklog},
		{"write_timeout", ws.RecycledTimeout},
		{"send_failed", ws.RecycledFailed},
	} {
		if recycled.count > 0 {
			put(WSClientsRecycled, float64(recycled.count), recycled.reason)
		}
	}
}

func collectWake(snapshot WakeReadout, put func(Metric, float64, ...string)) {
	for _, kind := range []struct {
		name   string
		counts WakeDeliveryReadout
	}{
		{"session", snapshot.Session}, {"timer", snapshot.Timer},
	} {
		if kind.counts.Delivered != 0 {
			put(WakeDeliveries, float64(kind.counts.Delivered), kind.name, "delivered")
		}
		if kind.counts.Failed != 0 {
			put(WakeDeliveries, float64(kind.counts.Failed), kind.name, "failed")
		}
	}
	if snapshot.Held != 0 {
		put(WakeHeld, float64(snapshot.Held))
	}
	if snapshot.CyclesRejected != 0 {
		put(WakeCyclesRejected, float64(snapshot.CyclesRejected))
	}
	if snapshot.DispatchFailed != 0 {
		put(Errors, float64(snapshot.DispatchFailed), "wake", "dispatch_failed")
	}
	if snapshot.WriteLost != 0 {
		put(Errors, float64(snapshot.WriteLost), "wake", "write_lost")
	}
}

func (r *Registry) collectProviders(values map[string]int, put func(Metric, float64, ...string)) bool {
	providers := make([]string, 0, len(values))
	for provider := range values {
		if !utf8.ValidString(provider) {
			return false
		}
		providers = append(providers, provider)
	}
	slices.Sort(providers)
	if dropped := len(providers) - MaxSeriesPerFamily; dropped > 0 {
		r.Add(MetricsSeriesDropped, int64(dropped), string(ProviderInflight))
		providers = providers[:MaxSeriesPerFamily]
	}
	for _, provider := range providers {
		put(ProviderInflight, float64(values[provider]), provider)
	}
	return true
}

func boolValue(value bool) float64 {
	if value {
		return 1
	}
	return 0
}

func defaultDBPath(home string) string { return filepath.Join(home, "core", "wing.db") }

func databaseSize(path string) (int64, bool, error) {
	if path == "" {
		return 0, false, nil
	}
	main, err := os.Stat(path)
	if errors.Is(err, os.ErrNotExist) {
		return 0, false, nil
	}
	if err != nil {
		return 0, false, err
	}
	if !main.Mode().IsRegular() {
		return 0, false, nil
	}
	wal, err := os.Stat(path + "-wal")
	if errors.Is(err, os.ErrNotExist) {
		return main.Size(), true, nil
	}
	if err != nil {
		return 0, false, err
	}
	if !wal.Mode().IsRegular() {
		return main.Size(), true, nil
	}
	return main.Size() + wal.Size(), true, nil
}
