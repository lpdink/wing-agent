// Package metrics owns process-local Prometheus telemetry for one Gateway.
package metrics

import (
	"context"
	"fmt"
	"log/slog"
	"math"
	"math/big"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"
)

const ContentType = "text/plain; version=0.0.4; charset=utf-8"
const MaxSeriesPerFamily = 512

// Metric names a declared metric family. The declaration fixes kind and label order.
type Metric string

type kind string

const (
	counterKind   kind = "counter"
	gaugeKind     kind = "gauge"
	histogramKind kind = "histogram"
)

type declaration struct {
	name    Metric
	kind    kind
	help    string
	labels  []string
	buckets []float64
	live    bool
}

func counter(name Metric, help string, labels ...string) declaration {
	return declaration{name: name, kind: counterKind, help: help, labels: labels}
}

func gauge(name Metric, help string, labels ...string) declaration {
	return declaration{name: name, kind: gaugeKind, help: help, labels: labels}
}

func readout(name Metric, help string, labels ...string) declaration {
	def := gauge(name, help, labels...)
	def.live = true
	return def
}

func cumulativeReadout(name Metric, help string, labels ...string) declaration {
	def := counter(name, help, labels...)
	def.live = true
	return def
}

func histogram(name Metric, help string, buckets []float64, labels ...string) declaration {
	if buckets == nil {
		buckets = []float64{.005, .01, .025, .05, .1, .25, .5, 1, 2.5, 5, 10, 30, 60}
	}
	return declaration{name: name, kind: histogramKind, help: help, buckets: buckets, labels: labels}
}

type sample struct {
	labels []string
	value  float64
	count  big.Int
	bins   []uint64
}

type family struct {
	declaration
	series        map[string]*sample
	warnedLabels  bool
	warnedDropped bool
}

// Identity resolves a provider/model against the current declarations. Return
// "other" for an unknown label according to the gateway's configuration policy.
type Identity func(provider, model string) (string, string)

type Options struct {
	Version   string
	Commit    string
	StartedAt time.Time
	Home      string
	DBPath    string
	Identity  Identity
	Logger    *slog.Logger
}

type Registry struct {
	mu       sync.Mutex
	families map[Metric]*family
	order    []Metric
	options  Options
	lag      time.Duration
	maxLag   time.Duration
	warned   bool
}

func New(options Options) *Registry {
	if options.StartedAt.IsZero() {
		options.StartedAt = time.Now()
	}
	if options.Version == "" {
		options.Version = "dev"
	}
	if options.Commit == "" {
		options.Commit = "unknown"
	}
	if options.Home != "" && options.DBPath == "" {
		options.DBPath = defaultDBPath(options.Home)
	}
	if options.Logger == nil {
		options.Logger = slog.New(slog.DiscardHandler)
	}
	r := &Registry{families: make(map[Metric]*family), options: options}
	for _, def := range declarations() {
		r.families[def.name] = &family{declaration: def, series: make(map[string]*sample)}
		r.order = append(r.order, def.name)
	}
	r.Set(BuildInfo, 1, options.Version, options.Commit)
	r.Add(DreamStarted, 0)
	for _, outcome := range []string{"timeout", "cancelled", "generation_error", "invalid", "empty", "unconfirmed", "partial", "write_error", "saved"} {
		r.Add(DreamFinished, 0, outcome)
	}
	for _, outcome := range []string{"inserted", "failed", "unconfirmed", "skipped"} {
		r.Add(DreamNotes, 0, outcome)
	}
	for _, source := range []string{"explicit", "dream", "trace"} {
		r.Add(MemoryHits, 0, source)
		r.Add(MemoryReads, 0, source)
	}
	for _, mode := range []string{"manual", "auto"} {
		for _, format := range []string{"missing_tags", "empty_summary", "tool_attempted", "noncanonical", "valid"} {
			r.Add(CompactionOutput, 0, mode, format)
		}
	}
	return r
}

// Add accumulates an exact nonnegative integer until the scrape projects it to binary64.
// Supply labels in declaration order.
func (r *Registry) Add(name Metric, amount int64, labels ...string) {
	if amount >= 0 {
		r.update(name, counterKind, labels, func(_ *family, s *sample) {
			s.count.Add(&s.count, big.NewInt(amount))
		})
	}
}

func (r *Registry) Set(name Metric, value float64, labels ...string) {
	r.update(name, gaugeKind, labels, func(_ *family, s *sample) { s.value = value })
}

func (r *Registry) Observe(name Metric, value float64, labels ...string) {
	if math.IsNaN(value) {
		return
	}
	r.update(name, histogramKind, labels, func(f *family, s *sample) {
		if s.bins == nil {
			s.bins = make([]uint64, len(f.buckets)+1)
		}
		index, _ := slices.BinarySearch(f.buckets, value)
		s.bins[index]++
		s.value += value
	})
}

type rejection uint8

const (
	accepted rejection = iota
	invalidLabels
	seriesDropped
)

func (r *Registry) update(name Metric, kind kind, labels []string, apply func(*family, *sample)) {
	r.mu.Lock()
	f := r.families[name]
	if f == nil || f.kind != kind || f.live || len(f.labels) != len(labels) {
		r.mu.Unlock()
		return
	}
	s, rejected, warn := f.sample(labels)
	if rejected == accepted {
		apply(f, s)
	} else if rejected == seriesDropped && name != MetricsSeriesDropped {
		r.incrementInternal(MetricsSeriesDropped, string(name))
	}
	r.mu.Unlock()
	if warn {
		if rejected == invalidLabels {
			r.options.Logger.Warn("Metric rejected a label that is not valid UTF-8", "family", name)
		} else {
			r.options.Logger.Warn("Metric reached its series limit", "family", name, "limit", MaxSeriesPerFamily)
		}
	}
}

func (f *family) sample(labels []string) (*sample, rejection, bool) {
	for _, label := range labels {
		if !utf8.ValidString(label) {
			warn := !f.warnedLabels
			f.warnedLabels = true
			return nil, invalidLabels, warn
		}
	}
	// Go quoted strings carry their own boundaries, even if a value contains NUL.
	var key strings.Builder
	for _, label := range labels {
		key.WriteString(strconv.Quote(label))
	}
	id := key.String()
	if existing := f.series[id]; existing != nil {
		return existing, accepted, false
	}
	if len(f.series) == MaxSeriesPerFamily {
		warn := !f.warnedDropped
		f.warnedDropped = true
		return nil, seriesDropped, warn
	}
	s := &sample{labels: slices.Clone(labels)}
	f.series[id] = s
	return s, accepted, false
}

// incrementInternal runs under mu. Its labels come from the fixed declaration list.
func (r *Registry) incrementInternal(name Metric, label string) {
	if s, _, _ := r.families[name].sample([]string{label}); s != nil {
		s.count.Add(&s.count, big.NewInt(1))
	}
}

type reading struct {
	labels []string
	value  float64
	bins   []uint64
}

type snapshot struct {
	declaration
	readings []reading
}

func (r *Registry) snapshots(live map[Metric][]reading, wakeOwnsErrors bool) []snapshot {
	r.mu.Lock()
	defer r.mu.Unlock()
	result := make([]snapshot, 0, len(r.order))
	for _, name := range r.order {
		f := r.families[name]
		result = append(result, snapshot{declaration: f.declaration})
		item := &result[len(result)-1]
		item.readings = live[name]
		if f.live {
			continue
		}
		for _, s := range f.series {
			// The wake snapshot owns its cumulative errors, including zero.
			if wakeOwnsErrors && name == Errors && s.labels[0] == "wake" {
				continue
			}
			value := s.value
			if f.kind == counterKind {
				value, _ = s.count.Float64()
			}
			item.readings = append(item.readings, reading{s.labels, value, slices.Clone(s.bins)})
		}
	}
	return result
}

func render(snapshots []snapshot) string {
	var body strings.Builder
	for _, snapshot := range snapshots {
		fmt.Fprintf(&body, "# HELP %s %s\n# TYPE %s %s\n", snapshot.name, escapeText(snapshot.help), snapshot.name, snapshot.kind)
		slices.SortFunc(snapshot.readings, func(a, b reading) int { return slices.Compare(a.labels, b.labels) })
		for _, s := range snapshot.readings {
			name := string(snapshot.name)
			labels := renderLabels(snapshot.labels, s.labels)
			if snapshot.kind != histogramKind {
				fmt.Fprintf(&body, "%s%s %s\n", name, labels, number(s.value))
				continue
			}
			bucketLabels := append(slices.Clone(snapshot.labels), "le")
			values := append(slices.Clone(s.labels), "")
			var count uint64
			for i, occurrences := range s.bins {
				bound := "+Inf"
				if i < len(snapshot.buckets) {
					bound = number(snapshot.buckets[i])
				}
				values[len(values)-1] = bound
				count += occurrences
				fmt.Fprintf(&body, "%s_bucket%s %d\n", name, renderLabels(bucketLabels, values), count)
			}
			fmt.Fprintf(&body, "%s_sum%s %s\n%s_count%s %d\n", name, labels, number(s.value), name, labels, count)
		}
	}
	return body.String()
}

func escapeText(value string) string {
	return strings.ReplaceAll(strings.ReplaceAll(value, `\`, `\\`), "\n", `\n`)
}

func renderLabels(names, values []string) string {
	if len(names) == 0 {
		return ""
	}
	var labels strings.Builder
	labels.WriteByte('{')
	for i, name := range names {
		if i > 0 {
			labels.WriteByte(',')
		}
		fmt.Fprintf(&labels, `%s="%s"`, name, strings.ReplaceAll(escapeText(values[i]), `"`, `\"`))
	}
	labels.WriteByte('}')
	return labels.String()
}

func number(value float64) string {
	if value == math.Trunc(value) {
		return strconv.FormatFloat(value, 'f', -1, 64)
	}
	return strconv.FormatFloat(value, 'g', -1, 64)
}

// RunHeartbeat samples scheduler latency once per second until ctx is canceled.
// The application owns this worker's lifetime and starts it once per registry.
func (r *Registry) RunHeartbeat(ctx context.Context) {
	deadline := time.Now().Add(time.Second)
	var nextDump time.Time
	timer := time.NewTimer(time.Second)
	defer timer.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-timer.C:
			now := time.Now()
			lag := max(0, now.Sub(deadline))
			r.mu.Lock()
			r.lag = lag
			r.maxLag = max(r.maxLag, lag)
			r.mu.Unlock()
			deadline = deadline.Add(lag.Truncate(time.Second) + time.Second)
			timer.Reset(time.Until(deadline))
			if lag >= 500*time.Millisecond && !now.Before(nextDump) && ctx.Err() == nil {
				nextDump = now.Add(3 * time.Second)
				stack := make([]byte, 32<<10)
				n := runtime.Stack(stack, true)
				r.Add(EventLoopStallDumps, 1)
				r.options.Logger.WarnContext(ctx, "Gateway scheduler heartbeat delayed", "delay", lag, "goroutines", string(stack[:n]))
			}
		}
	}
}
