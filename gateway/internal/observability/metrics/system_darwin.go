package metrics

import (
	"encoding/binary"
	"runtime"

	"golang.org/x/sys/unix"
)

func peakRSSBytes(usage unix.Rusage) float64 { return float64(usage.Maxrss) }
func openFDs() (int, bool)                   { return countEntries("/dev/fd", 1) }
func diskBlockSize(fs unix.Statfs_t) float64 { return float64(fs.Bsize) }

func threadCount() (int, bool) {
	threads, _ := runtime.ThreadCreateProfile(nil)
	return threads, true
}

func readHost(values map[Metric][]float64) {
	if total, err := unix.SysctlUint64("hw.memsize"); err == nil {
		values[HostMemoryTotal] = []float64{float64(total)}
	}
	// xsw_usage starts with three uint64 fields: total, available, used.
	if swap, err := unix.SysctlRaw("vm.swapusage"); err == nil && len(swap) >= 24 {
		values[HostSwapTotal] = []float64{float64(binary.NativeEndian.Uint64(swap))}
		values[HostSwapUsed] = []float64{float64(binary.NativeEndian.Uint64(swap[16:]))}
	}
	// struct loadavg on 64-bit Darwin has three uint32 readings, alignment
	// padding, and one native long containing the fixed-point scale.
	if load, err := unix.SysctlRaw("vm.loadavg"); err == nil && len(load) == 24 {
		if scale := binary.NativeEndian.Uint64(load[16:]); scale > 0 {
			values[HostLoad] = []float64{
				float64(binary.NativeEndian.Uint32(load)) / float64(scale),
				float64(binary.NativeEndian.Uint32(load[4:])) / float64(scale),
				float64(binary.NativeEndian.Uint32(load[8:])) / float64(scale),
			}
		}
	}
}
