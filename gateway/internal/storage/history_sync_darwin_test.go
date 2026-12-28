package storage

import (
	"os"
	"testing"

	"golang.org/x/sys/unix"
)

func TestSyncDarwinFileRetriesOnlyEINTR(t *testing.T) {
	file, err := os.CreateTemp(t.TempDir(), "sync")
	must(t, err)
	t.Cleanup(func() { must(t, file.Close()) })
	for _, want := range []error{nil, unix.EIO} {
		calls := 0
		err := syncDarwinFile(file, func(uintptr) error {
			calls++
			switch calls {
			case 1:
				return unix.EINTR
			case 2:
				return want
			default:
				return nil
			}
		})
		if err != want || calls != 2 {
			t.Fatalf("sync returned %v after %d calls, want %v after 2 calls", err, calls, want)
		}
	}
}
