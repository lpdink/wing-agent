package storage

import (
	"os"

	"golang.org/x/sys/unix"
)

func syncAppendHistory(file *os.File) error {
	return syncDarwinFile(file, func(fd uintptr) error {
		return unix.Fsync(int(fd))
	})
}

// Order the witness and any history already fsynced on this device before
// the witness rename. The subsequent directory sync confirms durability.
func syncAppendWitness(file *os.File) error {
	err := syncDarwinFile(file, func(fd uintptr) error {
		_, err := unix.FcntlInt(fd, unix.F_BARRIERFSYNC, 0)
		return err
	})
	if err == unix.ENOTSUP {
		return file.Sync()
	}
	return err
}

func syncDarwinFile(file *os.File, syncFD func(uintptr) error) error {
	raw, err := file.SyscallConn()
	if err != nil {
		return err
	}
	var syncErr error
	if err := raw.Control(func(fd uintptr) {
		for {
			syncErr = syncFD(fd)
			if syncErr != unix.EINTR {
				return
			}
		}
	}); err != nil {
		return err
	}
	return syncErr
}
