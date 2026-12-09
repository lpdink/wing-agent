package metrics

import (
	"errors"
	"os"
	"path/filepath"
	"slices"
	"time"
	"unicode/utf8"
)

type SessionReadout struct {
	Idle, Working, Waiting int
	AsksOpen               int
}

// Sources supplies the state owned by other gateway packages. Each optional
// reader is invoked once per scrape and must provide its own race-free snapshot.
// An error omits its samples and increments each affected collector's counter.
type Sources struct {
	SetupMode       bool
	DBReady         bool
	WSClients       func() (int, error)
	Backlog         func() (totalBytes, maxBytes int64, err error)
	RemoteToolHosts func() (int, error)
	Terminals       func() (int, error)
	Sessions        func() (SessionReadout, error)
	Providers       func() (map[string]int, error)
	Subscribers     func() (int, error)
}

// Render exposes Prometheus text 0.0.4. Scrape authorization and the metrics
// enabled switch are enforced by the HTTP boundary before invoking this method.
func (r *Registry) Render(sources Sources) string {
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
		{WSClients, sources.WSClients}, {RemoteToolHosts, sources.RemoteToolHosts}, {Terminals, sources.Terminals},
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
	if sources.Backlog != nil {
		total, maximum, err := sources.Backlog()
		if err != nil {
			failed(WSBacklog, WSBacklogMax)
		} else {
			put(WSBacklog, float64(total))
			put(WSBacklogMax, float64(maximum))
		}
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
	body := render(r.snapshots(live))
	r.Set(ScrapeDuration, time.Since(started).Seconds())
	return body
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
