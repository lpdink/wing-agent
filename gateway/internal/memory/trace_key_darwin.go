package memory

import (
	"fmt"
	"io/fs"
	"syscall"
)

func historyFileKey(info fs.FileInfo) string {
	stat := info.Sys().(*syscall.Stat_t)
	return fmt.Sprintf("%d:%d:%d:%d:%d", stat.Dev, stat.Ino, info.Size(), info.ModTime().UnixNano(), stat.Ctimespec.Nano())
}
