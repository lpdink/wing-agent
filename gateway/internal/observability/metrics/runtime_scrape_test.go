package metrics_test

import (
	"runtime"
	runtimemetrics "runtime/metrics"
	"strconv"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
)

var latencyLabels = []string{"0.000016384", "0.000131072", "0.001048576", "0.01048576", "0.100663296"}

func TestGoReadoutFamilies(t *testing.T) {
	r := metrics.New(metrics.Options{})
	body := r.Render(metrics.Sources{})
	for _, family := range []string{
		"heap_live_bytes", "heap_objects_bytes", "heap_goal_bytes", "heap_released_bytes", "heap_objects",
		"heap_allocated_bytes_total", "heap_freed_bytes_total", "gc_cycles_total", "goroutines", "gomaxprocs",
		"gc_pauses_total", "gc_pauses_at_least_total", "sched_latency_samples_total", "sched_latency_samples_at_least_total",
	} {
		name := "wing_go_" + family
		kind := "gauge"
		if strings.HasSuffix(name, "_total") {
			kind = "counter"
		}
		if strings.Count(body, "# HELP "+name+" ") != 1 || strings.Count(body, "# TYPE "+name+" "+kind+"\n") != 1 {
			t.Errorf("expected HELP and TYPE %s %s", name, kind)
		}
		if strings.HasSuffix(name, "_at_least_total") {
			for _, label := range latencyLabels {
				scrapeUint(t, body, name+`{ge_seconds="`+label+`"}`)
			}
		} else {
			scrapeUint(t, body, name)
		}
	}
	if n := strings.Count(body, "\nwing_go_"); n != 22 {
		t.Errorf("got %d Go samples, want exactly 22", n)
	}
	if scrapeUint(t, body, "wing_go_gomaxprocs") != uint64(runtime.GOMAXPROCS(0)) || scrapeUint(t, body, "wing_go_goroutines") == 0 {
		t.Error("invalid scheduler gauges")
	}
	allocated := scrapeUint(t, body, "wing_go_heap_allocated_bytes_total")
	freed := scrapeUint(t, body, "wing_go_heap_freed_bytes_total")
	if allocated == 0 || allocated-freed != scrapeUint(t, body, "wing_go_heap_objects_bytes") {
		t.Errorf("inconsistent heap snapshot: allocated %d, freed %d", allocated, freed)
	}
}

// Bound a scrape with independent runtime reads. Counts can increase between reads.
func runtimeCounters(t *testing.T) map[string]uint64 {
	t.Helper()
	samples := []runtimemetrics.Sample{
		{Name: "/gc/cycles/forced:gc-cycles"}, {Name: "/gc/cycles/total:gc-cycles"},
		{Name: "/gc/heap/allocs:bytes"}, {Name: "/gc/heap/frees:bytes"},
		{Name: "/sched/pauses/total/gc:seconds"}, {Name: "/sched/latencies:seconds"},
	}
	runtimemetrics.Read(samples)
	counts := map[string]uint64{
		"forced": samples[0].Value.Uint64(), "wing_go_gc_cycles_total": samples[1].Value.Uint64(),
		"wing_go_heap_allocated_bytes_total": samples[2].Value.Uint64(), "wing_go_heap_freed_bytes_total": samples[3].Value.Uint64(),
	}
	for i, prefix := range []string{"wing_go_gc_pauses", "wing_go_sched_latency_samples"} {
		h := samples[4+i].Value.Float64Histogram()
		for _, n := range h.Counts {
			counts[prefix+"_total"] += n
		}
		for _, label := range latencyLabels {
			threshold, err := strconv.ParseFloat(label, 64)
			if err != nil {
				t.Fatal(err)
			}
			var count uint64
			for j, n := range h.Counts {
				if h.Buckets[j] >= threshold {
					count += n
				}
			}
			counts[prefix+`_at_least_total{ge_seconds="`+label+`"}`] = count
		}
	}
	return counts
}

func TestGoScrapesUseRuntimeCountersWithoutForcingGC(t *testing.T) {
	r := metrics.New(metrics.Options{})
	for i := range 4 {
		t.Run(strconv.Itoa(i), func(t *testing.T) {
			t.Parallel()
			before := runtimeCounters(t)
			for range 4 {
				r.Add("wing_go_gc_cycles_total", 1<<40)
				r.Add("wing_go_gc_pauses_at_least_total", 1, "unknown")
				r.Set("wing_go_goroutines", -1)
				body := r.Render(metrics.Sources{})
				after := runtimeCounters(t)
				if before["forced"] != after["forced"] {
					t.Fatal("scrape forced a GC")
				}
				if strings.Contains(body, `ge_seconds="unknown"`) || scrapeUint(t, body, "wing_go_goroutines") == 0 {
					t.Fatal("live metric accepted an update")
				}
				for name, min := range before {
					if name == "forced" {
						continue
					}
					if n := scrapeUint(t, body, name); n < min || n > after[name] {
						t.Errorf("%s = %d, outside runtime bounds [%d, %d]", name, n, min, after[name])
					}
				}
				before = after
			}
		})
	}
}
