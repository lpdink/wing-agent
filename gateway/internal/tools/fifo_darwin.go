package tools

import (
	"syscall"
	"time"
	"unsafe"
)

// Darwin select reports readability on a disconnected writer even when the
// writer sent no data. Kqueue and poll do not report that transition for FIFOs.
func fifoReadable(fd uintptr) (bool, error) {
	const wordBits = 32
	word, mask := fd/wordBits, uint32(1)<<(fd%wordBits)
	var small [32]uint32
	bits := small[:]
	if word >= uintptr(len(bits)) {
		bits = make([]uint32, word+1)
	}
	bits[word] = mask
	timeout := syscall.NsecToTimeval(int64(15 * time.Millisecond))
	// The native syscall supports variable-length bitsets. The libc select
	// wrapper linked by syscall.Select rejects descriptors >= FD_SETSIZE.
	_, _, errno := syscall.Syscall6(syscall.SYS_SELECT_NOCANCEL, fd+1, uintptr(unsafe.Pointer(&bits[0])), 0, 0, uintptr(unsafe.Pointer(&timeout)), 0)
	if errno != 0 {
		return false, errno
	}
	return bits[word]&mask != 0, nil
}
