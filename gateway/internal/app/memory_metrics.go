package app

import (
	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
)

func observeMemory(registry *metrics.Registry) func(string, string) {
	return func(metric, source string) {
		if metric == "reads" {
			registry.Add(metrics.MemoryReads, 1, source)
		} else {
			registry.Add(metrics.MemoryHits, 1, source)
		}
	}
}

func observeDreamNotes(registry *metrics.Registry) func(string, int64) {
	return func(outcome string, count int64) { registry.Add(metrics.DreamNotes, count, outcome) }
}
