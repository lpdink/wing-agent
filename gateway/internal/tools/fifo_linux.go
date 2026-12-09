package tools

import (
	"syscall"
	"time"
	"unsafe"
)

// Linux poll reports POLLHUP only after at least one writer has connected.
func fifoReadable(fd uintptr) (bool, error) {
	const pollIn, pollHangup, pollInvalid = 0x01, 0x10, 0x20
	fds := struct {
		fd              int32
		events, revents int16
	}{fd: int32(fd), events: pollIn}
	timeout := syscall.NsecToTimespec(int64(15 * time.Millisecond))
	_, _, errno := syscall.Syscall6(syscall.SYS_PPOLL, uintptr(unsafe.Pointer(&fds)), 1, uintptr(unsafe.Pointer(&timeout)), 0, 0, 0)
	if errno != 0 {
		return false, errno
	}
	if fds.revents&pollInvalid != 0 {
		return false, syscall.EBADF
	}
	return fds.revents&(pollIn|pollHangup) != 0, nil
}
