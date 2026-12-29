package metrics

import (
	"math"
	"os"
	"strconv"
	"strings"

	"golang.org/x/sys/unix"
)

func peakRSSBytes(usage unix.Rusage) float64 { return float64(usage.Maxrss) * 1024 }
func openFDs() (int, bool)                   { return countEntries("/proc/self/fd", 1) }
func threadCount() (int, bool)               { return countEntries("/proc/self/task", 0) }

func currentRSSBytes() (uint64, bool) {
	data, err := os.ReadFile("/proc/self/statm")
	if err != nil {
		return 0, false
	}
	return statmRSSBytes(string(data), uint64(os.Getpagesize()))
}

func statmRSSBytes(data string, pageSize uint64) (uint64, bool) {
	fields := strings.Fields(data)
	if len(fields) < 2 || pageSize == 0 {
		return 0, false
	}
	pages, err := strconv.ParseUint(fields[1], 10, 64)
	if err != nil || pages > math.MaxUint64/pageSize {
		return 0, false
	}
	return pages * pageSize, true
}

func diskBlockSize(fs unix.Statfs_t) float64 {
	if fs.Frsize > 0 {
		return float64(fs.Frsize)
	}
	return float64(fs.Bsize)
}

func readHost(values map[Metric][]float64) {
	var info unix.Sysinfo_t
	if unix.Sysinfo(&info) == nil {
		const loadScale = 1 << 16
		values[HostLoad] = []float64{float64(info.Loads[0]) / loadScale, float64(info.Loads[1]) / loadScale, float64(info.Loads[2]) / loadScale}
	}
	data, err := os.ReadFile("/proc/meminfo")
	if err != nil {
		return
	}
	memory := make(map[string]uint64)
	for _, line := range strings.Split(string(data), "\n") {
		key, raw, ok := strings.Cut(line, ":")
		if !ok {
			continue
		}
		switch key {
		case "MemTotal", "MemAvailable", "SwapTotal", "SwapFree":
			fields := strings.Fields(raw)
			if len(fields) == 2 && fields[1] == "kB" {
				if n, err := strconv.ParseUint(fields[0], 10, 54); err == nil {
					memory[key] = n * 1024
				}
			}
		}
	}
	if total, ok := memory["MemTotal"]; ok {
		values[HostMemoryTotal] = []float64{float64(total)}
		if available, ok := memory["MemAvailable"]; ok {
			values[HostMemoryAvailable] = []float64{float64(available)}
		}
	}
	if total, ok := memory["SwapTotal"]; ok {
		if free, ok := memory["SwapFree"]; ok && free <= total {
			values[HostSwapTotal] = []float64{float64(total)}
			values[HostSwapUsed] = []float64{float64(total - free)}
		}
	}
}
