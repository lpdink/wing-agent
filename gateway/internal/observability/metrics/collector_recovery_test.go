package metrics

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestScrapeOmitsFailedCollectorsAndRecoversWithoutStaleSamples(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	if err := os.WriteFile(path, []byte("main"), 0o600); err != nil {
		t.Fatal(err)
	}
	registry := New(Options{DBPath: path})
	healthy := Sources{
		DBReady:     true,
		Sessions:    func() (SessionReadout, error) { return SessionReadout{Working: 3, AsksOpen: 2}, nil },
		Subscribers: func() (int, error) { return 5, nil },
	}
	requireLines(t, registry.Render(healthy), `wing_db_size_bytes 4`, `wing_asks_open 2`, `wing_event_bus_subscribers 5`)
	// A symlink loop makes Stat fail even when tests run with elevated permissions.
	wal := path + "-wal"
	if err := os.Symlink(wal, wal); err != nil {
		t.Fatal(err)
	}
	unavailable := errors.New("snapshot unavailable")
	degraded := registry.Render(Sources{
		DBReady:     true,
		Sessions:    func() (SessionReadout, error) { return SessionReadout{}, unavailable },
		Subscribers: func() (int, error) { return 0, unavailable },
	})
	requireLines(t, degraded, `wing_db_ready 1`)
	for _, metric := range []string{"wing_db_size_bytes", "wing_event_bus_subscribers", "wing_sessions_live", "wing_asks_open"} {
		if strings.Contains(degraded, "\n"+metric) {
			t.Errorf("failed scrape retained %s sample", metric)
		}
		requireLines(t, degraded, `wing_metrics_collector_errors_total{collector="`+metric+`"} 1`)
	}
	if err := os.Remove(wal); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(wal, []byte("new"), 0o600); err != nil {
		t.Fatal(err)
	}
	requireLines(t, registry.Render(healthy),
		`wing_db_size_bytes 7`, `wing_sessions_live{status="working"} 3`, `wing_asks_open 2`,
		`wing_event_bus_subscribers 5`, `wing_metrics_collector_errors_total{collector="wing_db_size_bytes"} 1`)
}

func TestScrapeOmitsUnavailableRSSAndRecovers(t *testing.T) {
	const failure = `wing_metrics_collector_errors_total{collector="wing_process_resident_memory_bytes"} `
	registry := New(Options{})
	scrape := func(rss uint64, ok bool) string {
		t.Helper()
		body := registry.renderWithRSS(Sources{}, func() (uint64, bool) { return rss, ok })
		if !strings.Contains(body, "\nwing_process_resident_memory_peak_bytes ") {
			t.Error("missing peak RSS sample")
		}
		return body
	}
	requireLines(t, scrape(4096, true), "wing_process_resident_memory_bytes 4096")
	for _, count := range []string{"1", "2"} {
		body := scrape(0, false)
		if strings.Contains(body, "\nwing_process_resident_memory_bytes") {
			t.Error("reported current RSS despite failed read")
		}
		requireLines(t, body, failure+count)
	}
	requireLines(t, scrape(8192, true), "wing_process_resident_memory_bytes 8192", failure+"2")
}
