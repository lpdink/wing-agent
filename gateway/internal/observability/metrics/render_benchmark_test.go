package metrics_test

import (
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
)

func BenchmarkRegistryRender(b *testing.B) {
	b.Run("Idle", func(b *testing.B) {
		benchmarkRender(b, metrics.New(metrics.Options{Home: b.TempDir()}), metrics.Sources{})
	})
	b.Run("Active", func(b *testing.B) {
		r := metrics.New(metrics.Options{Home: b.TempDir()})
		duration := 2 * time.Second
		r.RecordTurn("success", 3, &duration)
		r.RecordHTTP("GET", "/api/health", "/api/health", 200, time.Millisecond)
		r.RecordEvent("turn_result", 100*time.Microsecond)
		r.RecordLLMUsage(b.Context(), metrics.LLMUsage{PromptTokens: 100, CompletionTokens: 20, Duration: duration, FirstChunk: time.Second})
		benchmarkRender(b, r, metrics.Sources{
			DBReady:     true,
			Sessions:    func() (metrics.SessionReadout, error) { return metrics.SessionReadout{Working: 2, Idle: 5}, nil },
			Providers:   func() (map[string]int, error) { return map[string]int{"probe": 2}, nil },
			Subscribers: func() (int, error) { return 1, nil },
			WebSockets:  func() (metrics.WebSocketReadout, error) { return metrics.WebSocketReadout{Clients: 1}, nil },
		})
	})
}

func benchmarkRender(b *testing.B, r *metrics.Registry, sources metrics.Sources) {
	// The first scrape has no previous scrape duration.
	r.Render(sources)
	var body string
	b.ReportAllocs()
	for b.Loop() {
		body = r.Render(sources)
	}
	b.ReportMetric(float64(len(body)), "bytes/response")
	b.ReportMetric(float64(strings.Count(body, "\nwing_")), "samples/response")
}
