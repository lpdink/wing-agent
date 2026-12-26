package app

import (
	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
)

const (
	memoryHits  metrics.Metric = "wing_memory_hits_total"
	memoryReads metrics.Metric = "wing_memory_reads_total"
)

func observeMemory(registry *metrics.Registry) func(string, string) {
	for _, source := range []string{memory.Explicit, memory.Dream, memory.Trace} {
		registry.Add(memoryHits, 0, source)
		registry.Add(memoryReads, 0, source)
	}
	return func(metric, source string) {
		if metric == "reads" {
			registry.Add(memoryReads, 1, source)
		} else {
			registry.Add(memoryHits, 1, source)
		}
	}
}

const (
	memoryTraceCoverage metrics.Metric = "wing_memory_trace_attribution_ratio"
	dreamFinished       metrics.Metric = "wing_dream_finished_total"
	dreamNotes          metrics.Metric = "wing_dream_notes_total"
)

func observeDream(registry *metrics.Registry) memory.DreamObserver {
	registry.Add(metrics.DreamStarted, 0)
	for _, outcome := range []string{"timeout", "cancelled", "generation_error", "invalid", "empty", "unconfirmed", "partial", "write_error", "saved"} {
		registry.Add(dreamFinished, 0, outcome)
	}
	for _, outcome := range []string{"inserted", "failed", "unconfirmed", "skipped"} {
		registry.Add(dreamNotes, 0, outcome)
	}
	return memory.DreamObserver{
		Started:  func() { registry.Add(metrics.DreamStarted, 1) },
		Finished: func(outcome string) { registry.Add(dreamFinished, 1, outcome) },
		Note:     func(outcome string, count int64) { registry.Add(dreamNotes, count, outcome) },
	}
}
