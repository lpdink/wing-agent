package storage

import (
	"io/fs"
	"os"
	"testing"
	"time"
)

func TestSpillSweepExpiresAndEvictsOnlyItsOwnFiles(t *testing.T) {
	root := t.TempDir()
	now := time.Date(2026, 12, 26, 12, 0, 0, 0, time.UTC)
	const payload = "bytes"
	for _, row := range []struct {
		name string
		age  time.Duration
	}{
		{"wing_truncated_expired.txt", 8 * 24 * time.Hour},
		{"wing_truncated_at-cutoff.txt", spillMaxAge},
		{"wing_truncated_recent.txt", time.Hour},
		{"wing_truncated_new.txt", 0},
		{"wing_truncated_other.log", 10 * 24 * time.Hour},
		{"foreign.txt", 10 * 24 * time.Hour},
	} {
		path := pathIn(root, row.name)
		writeAt(t, path, []byte(payload))
		stamp := now.Add(-row.age)
		must(t, os.Chtimes(path, stamp, stamp))
	}
	link := pathIn(root, "wing_truncated_link.txt")
	must(t, os.Symlink(pathIn(root, "foreign.txt"), link))
	directory := pathIn(root, "wing_truncated_dir.txt")
	must(t, os.Mkdir(directory, 0o700))
	result, err := sweepSpills(t.Context(), root, now.Add(-spillMaxAge), 2*int64(len(payload)))
	must(t, err)
	if want := (SpillSweep{Scanned: 4, Expired: 1, Evicted: 1, RemovedBytes: 10, KeptBytes: 10}); result != want {
		t.Fatalf("sweep: %+v, want %+v", result, want)
	}
	assertAbsent(t, pathIn(root, "wing_truncated_expired.txt"))
	assertAbsent(t, pathIn(root, "wing_truncated_at-cutoff.txt"))
	for _, name := range []string{"foreign.txt", "wing_truncated_other.log", "wing_truncated_recent.txt", "wing_truncated_new.txt"} {
		assertHistoryBytes(t, pathIn(root, name), []byte(payload))
	}
	if info, err := os.Lstat(link); err != nil || info.Mode()&fs.ModeSymlink == 0 {
		t.Fatalf("unrelated symlink was changed: %v", err)
	}
	if info, err := os.Lstat(directory); err != nil || !info.IsDir() {
		t.Fatalf("unrelated directory was changed: %v", err)
	}
}

func TestSpillSweepCountsFailedRemovalOnce(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("test requires filesystem permission enforcement for the current user")
	}
	root := t.TempDir()
	path := pathIn(root, "wing_truncated_locked.txt")
	writeAt(t, path, []byte("failed"))
	must(t, os.Chmod(root, 0o500))
	defer func() { must(t, os.Chmod(root, 0o700)) }()
	result, err := sweepSpills(t.Context(), root, time.Now().Add(time.Hour), 0)
	if err == nil || result.Failures != 1 || result.KeptBytes != 6 || result.RemovedBytes != 0 {
		t.Fatalf("failure was lost or retried: %+v, %v", result, err)
	}
	assertHistoryBytes(t, path, []byte("failed"))
}
