package process

import (
	"syscall"
	"unsafe"
)

// waitExited observes the exit without releasing the PID to the kernel.
func waitExited(pid int) error {
	const pPID = 1
	var info [16]uint64 // Linux siginfo_t is 128 bytes, aligned to a machine word.
	for {
		_, _, errno := syscall.Syscall6(syscall.SYS_WAITID, pPID, uintptr(pid), uintptr(unsafe.Pointer(&info)), syscall.WEXITED|syscall.WNOWAIT, 0, 0)
		if errno == syscall.EINTR {
			continue
		}
		if errno != 0 {
			return errno
		}
		return nil
	}
}
