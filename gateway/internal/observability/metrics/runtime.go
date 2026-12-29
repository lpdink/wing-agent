package metrics

import (
	"math"
	runtimemetrics "runtime/metrics"
	"strconv"
)

var runtimeReadouts = [...]struct {
	key             string
	metric, atLeast Metric
}{
	{"/gc/heap/live:bytes", GoHeapLiveBytes, ""},
	{"/memory/classes/heap/objects:bytes", GoHeapObjectsBytes, ""},
	{"/gc/heap/goal:bytes", GoHeapGoalBytes, ""},
	{"/memory/classes/heap/released:bytes", GoHeapReleasedBytes, ""},
	{"/gc/heap/objects:objects", GoHeapObjects, ""},
	{"/gc/heap/allocs:bytes", GoHeapAllocatedBytes, ""},
	{"/gc/heap/frees:bytes", GoHeapFreedBytes, ""},
	{"/gc/cycles/total:gc-cycles", GoGCCycles, ""},
	{"/sched/goroutines:goroutines", GoGoroutines, ""},
	{"/sched/gomaxprocs:threads", GoMaxProcs, ""},
	{"/sched/pauses/total/gc:seconds", GoGCPauses, GoGCPausesAtLeast},
	{"/sched/latencies:seconds", GoSchedLatencySamples, GoSchedLatencySamplesAtLeast},
}

func collectRuntime(read func([]runtimemetrics.Sample), put func(Metric, float64, ...string), failed func(...Metric)) {
	// Read may reuse histogram storage, so each concurrent scrape owns its samples.
	var samples [len(runtimeReadouts)]runtimemetrics.Sample
	for i, def := range runtimeReadouts {
		samples[i].Name = def.key
	}
	read(samples[:])
	for i, def := range runtimeReadouts {
		v := samples[i].Value
		if def.atLeast != "" {
			if v.Kind() != runtimemetrics.KindFloat64Histogram {
				failed(def.metric, def.atLeast)
				continue
			}
			collectLatency(v.Float64Histogram(), def.metric, def.atLeast, put, failed)
		} else if v.Kind() == runtimemetrics.KindUint64 {
			put(def.metric, float64(v.Uint64()))
		} else {
			failed(def.metric)
		}
	}
}

// Go's disjoint buckets include their lower bound. A suffix sum at a native
// edge is exact, even when many observations equal the threshold.
func collectLatency(h *runtimemetrics.Float64Histogram, total, atLeast Metric, put func(Metric, float64, ...string), failed func(...Metric)) {
	// Both runtime latency distributions include underflow and overflow buckets.
	if h == nil || len(h.Counts) == 0 || len(h.Buckets) != len(h.Counts)+1 ||
		!math.IsInf(h.Buckets[0], -1) || !math.IsInf(h.Buckets[len(h.Counts)], 1) {
		failed(total, atLeast)
		return
	}
	thresholds := [...]float64{16384 / 1e9, 131072 / 1e9, 1048576 / 1e9, 10485760 / 1e9, 100663296 / 1e9}
	var counts [len(thresholds)]uint64
	next := len(thresholds) - 1
	var sum uint64
	for i := len(h.Counts) - 1; i >= 0; i-- {
		if !(h.Buckets[i] < h.Buckets[i+1]) || h.Counts[i] > math.MaxUint64-sum {
			failed(total, atLeast)
			return
		}
		sum += h.Counts[i]
		if next >= 0 && h.Buckets[i] == thresholds[next] {
			counts[next] = sum
			next--
		}
	}
	put(total, float64(sum))
	if next >= 0 {
		// A changed bucket layout still gives a valid total, but no complete threshold family.
		failed(atLeast)
		return
	}
	for i, seconds := range thresholds {
		put(atLeast, float64(counts[i]), strconv.FormatFloat(seconds, 'f', -1, 64))
	}
}
