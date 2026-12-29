package metrics_test

import (
	"os"
	"strconv"
	"strings"
	"testing"

	"golang.org/x/sys/unix"

	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
)

func scrapeUint(t *testing.T, body, series string) uint64 {
	t.Helper()
	prefix := "\n" + series + " "
	if n := strings.Count(body, prefix); n != 1 {
		t.Fatalf("got %d samples for %s, want one", n, series)
	}
	_, rest, _ := strings.Cut(body, prefix)
	text, _, _ := strings.Cut(rest, "\n")
	value, err := strconv.ParseUint(text, 10, 64)
	if err != nil {
		t.Fatalf("%s: %v", series, err)
	}
	return value
}

func TestResidentMemoryTracksNonHeapPages(t *testing.T) {
	const current = "wing_process_resident_memory_bytes"
	const peak = "wing_process_resident_memory_peak_bytes"
	r := metrics.New(metrics.Options{})
	before := r.Render(metrics.Sources{})
	if !strings.Contains(before, "# HELP "+current+" Current process resident memory in bytes\n# TYPE "+current+" gauge\n") {
		t.Fatal("missing current RSS gauge")
	}
	const size = 16 << 20
	pages, err := unix.Mmap(-1, 0, size, unix.PROT_READ|unix.PROT_WRITE, unix.MAP_PRIVATE|unix.MAP_ANON)
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < len(pages); i += os.Getpagesize() {
		pages[i] = 1
	}
	during := r.Render(metrics.Sources{})
	if err := unix.Munmap(pages); err != nil {
		t.Fatal(err)
	}
	after := r.Render(metrics.Sources{})
	start, high, end := scrapeUint(t, before, current), scrapeUint(t, during, current), scrapeUint(t, after, current)
	// statm is approximate, and the Go heap may change independently of the mapping.
	if start == 0 || end == 0 || high < max(start, end)+size/2 {
		t.Fatalf("RSS before, during, after mapping %d bytes: %d, %d, %d", size, start, high, end)
	}
	if p := scrapeUint(t, during, peak); p == 0 || scrapeUint(t, after, peak) < p {
		t.Fatal("peak RSS lost its high-water mark")
	}
}
