package metrics

import (
	"maps"
	"math"
	runtimemetrics "runtime/metrics"
	"slices"
	"testing"
)

func TestRuntimeReadOnceAndRejectMissingOrWrongKinds(t *testing.T) {
	reads := 0
	read := func(samples []runtimemetrics.Sample) {
		reads++
		for i, s := range samples {
			switch s.Name {
			case "/gc/heap/live:bytes":
				samples[i].Name = "/missing:bytes"
			case "/gc/heap/objects:objects":
				samples[i].Name = "/sched/latencies:seconds"
			case "/sched/pauses/total/gc:seconds":
				samples[i].Name = "/gc/heap/live:bytes"
			}
		}
		runtimemetrics.Read(samples)
	}
	got := make(map[Metric]int)
	failures := make(map[Metric]int)
	collectRuntime(read, func(name Metric, _ float64, _ ...string) { got[name]++ }, func(names ...Metric) {
		for _, name := range names {
			failures[name]++
		}
	})
	want := map[Metric]int{GoHeapLiveBytes: 1, GoHeapObjects: 1, GoGCPauses: 1, GoGCPausesAtLeast: 1}
	if reads != 1 || !maps.Equal(failures, want) {
		t.Fatalf("reads = %d, failures = %v, want one read and %v", reads, failures, want)
	}
	for name := range want {
		if got[name] != 0 {
			t.Errorf("exposed %s after failure", name)
		}
	}
	if len(got) != 10 || got[GoSchedLatencySamplesAtLeast] != 5 {
		t.Errorf("unexpected surviving readouts: %v", got)
	}
}

func TestLatencyUsesExactInclusiveLowerBounds(t *testing.T) {
	valid := func() *runtimemetrics.Float64Histogram {
		return &runtimemetrics.Float64Histogram{
			Buckets: []float64{math.Inf(-1), 0, .000016384, .0001, .000131072, .001048576, .01048576, .100663296, 1, math.Inf(1)},
			Counts:  []uint64{1, 2, 4, 8, 16, 32, 64, 128, 256},
		}
	}
	check := func(t *testing.T, h *runtimemetrics.Float64Histogram, want map[string]float64, failed ...Metric) {
		t.Helper()
		got := make(map[string]float64)
		var failures []Metric
		collectLatency(h, GoGCPauses, GoGCPausesAtLeast, func(name Metric, v float64, labels ...string) {
			switch {
			case name == GoGCPauses && len(labels) == 0:
				got["total"] = v
			case name == GoGCPausesAtLeast && len(labels) == 1:
				got[labels[0]] = v
			default:
				t.Errorf("unexpected sample %s %v", name, labels)
			}
		}, func(names ...Metric) { failures = append(failures, names...) })
		if !maps.Equal(got, want) || !slices.Equal(failures, failed) {
			t.Errorf("got counts %v, failures %v, want %v and %v", got, failures, want, failed)
		}
	}
	check(t, valid(), map[string]float64{
		"total": 511, "0.000016384": 508, "0.000131072": 496, "0.001048576": 480, "0.01048576": 448, "0.100663296": 384,
	})
	h := valid()
	clear(h.Counts)
	check(t, h, map[string]float64{
		"total": 0, "0.000016384": 0, "0.000131072": 0, "0.001048576": 0, "0.01048576": 0, "0.100663296": 0,
	})
	h = valid()
	h.Buckets[2] = math.Nextafter(h.Buckets[2], 0)
	check(t, h, map[string]float64{"total": 511}, GoGCPausesAtLeast)
	check(t, nil, nil, GoGCPauses, GoGCPausesAtLeast)
	for name, corrupt := range map[string]func(*runtimemetrics.Float64Histogram){
		"missing overflow": func(h *runtimemetrics.Float64Histogram) {
			h.Buckets = h.Buckets[:len(h.Buckets)-1]
			h.Counts = h.Counts[:len(h.Counts)-1]
		},
		"missing underflow": func(h *runtimemetrics.Float64Histogram) {
			h.Buckets = h.Buckets[1:]
			h.Counts = h.Counts[1:]
		},
		"truncated": func(h *runtimemetrics.Float64Histogram) { h.Counts = h.Counts[:6] },
		"duplicate": func(h *runtimemetrics.Float64Histogram) { h.Buckets[3] = h.Buckets[2] },
		"NaN":       func(h *runtimemetrics.Float64Histogram) { h.Buckets[4] = math.NaN() },
		"overflow":  func(h *runtimemetrics.Float64Histogram) { h.Counts[0] = math.MaxUint64 },
	} {
		t.Run(name, func(t *testing.T) {
			h := valid()
			corrupt(h)
			check(t, h, nil, GoGCPauses, GoGCPausesAtLeast)
		})
	}
}
