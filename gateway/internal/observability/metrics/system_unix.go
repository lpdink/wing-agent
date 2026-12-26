//go:build darwin || linux

package metrics

import (
	"os"

	"golang.org/x/sys/unix"
)

func systemReadings(home string) map[Metric][]float64 {
	values := make(map[Metric][]float64)
	var usage unix.Rusage
	if unix.Getrusage(unix.RUSAGE_SELF, &usage) == nil {
		seconds := float64(usage.Utime.Nano()+usage.Stime.Nano()) / 1e9
		values[ProcessCPU] = []float64{seconds}
		values[ProcessPeakRSS] = []float64{peakRSSBytes(usage)}
	}
	if count, ok := openFDs(); ok {
		values[ProcessOpenFDs] = []float64{float64(count)}
	}
	var limits unix.Rlimit
	if unix.Getrlimit(unix.RLIMIT_NOFILE, &limits) == nil && limits.Cur != unix.RLIM_INFINITY {
		values[ProcessMaxFDs] = []float64{float64(limits.Cur)}
	}
	if threads, ok := threadCount(); ok {
		values[ProcessThreads] = []float64{float64(threads)}
	}
	if home != "" {
		var fs unix.Statfs_t
		if unix.Statfs(home, &fs) == nil {
			block := diskBlockSize(fs)
			values[HomeDiskTotal] = []float64{block * float64(fs.Blocks)}
			values[HomeDiskFree] = []float64{block * float64(fs.Bavail)}
		}
	}
	readHost(values)
	return values
}

func countEntries(dir string, adjustment int) (int, bool) {
	entries, err := os.ReadDir(dir)
	return max(0, len(entries)-adjustment), err == nil
}
