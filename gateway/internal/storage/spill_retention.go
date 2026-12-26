package storage

import (
	"context"
	"errors"
	"fmt"
	"io/fs"
	"log/slog"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"syscall"
	"time"
)

const (
	spillPrefix  = "wing_truncated_"
	spillSuffix  = ".txt"
	spillMaxAge  = 7 * 24 * time.Hour
	spillMaxSize = 256 << 20
)

// SpillSweep reports a scan of the tool result files in the shared temporary directory.
type SpillSweep struct {
	Scanned, Expired, Evicted, Failures int
	RemovedBytes, KeptBytes             int64
}

// SweepSpills removes expired files and then evicts the oldest until the spill
// bytes are back under the cap. A partial failure is returned to the job host.
func SweepSpills(ctx context.Context, corePath string, now time.Time, logger *slog.Logger) (SpillSweep, error) {
	dir := filepath.Join(corePath, "tmp")
	result, err := sweepSpills(ctx, dir, now.Add(-spillMaxAge), spillMaxSize)
	if result.Expired+result.Evicted != 0 {
		logger.InfoContext(ctx, "Swept spilled tool results", "path", dir, "scanned", result.Scanned,
			"expired", result.Expired, "evicted", result.Evicted, "removed_bytes", result.RemovedBytes, "kept_bytes", result.KeptBytes)
	}
	if err != nil && ctx.Err() == nil {
		logger.WarnContext(ctx, "Spill retention incomplete", "path", dir, "failures", result.Failures, "error", err)
	}
	return result, err
}

func sweepSpills(ctx context.Context, dir string, cutoff time.Time, maxBytes int64) (SpillSweep, error) {
	var result SpillSweep
	if err := ctx.Err(); err != nil {
		return result, err
	}
	entries, err := os.ReadDir(dir)
	if errors.Is(err, fs.ErrNotExist) || errors.Is(err, syscall.ENOTDIR) {
		return result, nil
	}
	if err != nil {
		result.Failures++
		return result, err
	}
	var candidates []fs.FileInfo
	var samples []error
	failed := func(err error) {
		result.Failures++
		if len(samples) < 3 {
			samples = append(samples, err)
		}
	}
	for _, entry := range entries {
		if err := ctx.Err(); err != nil {
			return result, err
		}
		name := entry.Name()
		if !strings.HasPrefix(name, spillPrefix) || !strings.HasSuffix(name, spillSuffix) {
			continue
		}
		info, err := entry.Info()
		if errors.Is(err, fs.ErrNotExist) {
			continue
		}
		if err != nil {
			failed(err)
			continue
		}
		if info.Mode().IsRegular() {
			candidates = append(candidates, info)
			result.Scanned++
			result.KeptBytes += info.Size()
		}
	}
	sort.SliceStable(candidates, func(i, j int) bool { return candidates[i].ModTime().Before(candidates[j].ModTime()) })
	for _, info := range candidates {
		if err := ctx.Err(); err != nil {
			return result, err
		}
		expired := info.ModTime().Before(cutoff)
		if !expired && result.KeptBytes <= maxBytes {
			break
		}
		path := pathIn(dir, info.Name())
		current, err := os.Lstat(path)
		if err == nil && !os.SameFile(info, current) {
			result.KeptBytes -= info.Size()
			continue
		}
		if err == nil {
			err = unlinkIfPresent(path)
		}
		if err != nil && !errors.Is(err, fs.ErrNotExist) {
			failed(err)
			continue
		}
		if expired {
			result.Expired++
		} else {
			result.Evicted++
		}
		result.RemovedBytes += info.Size()
		result.KeptBytes -= info.Size()
	}
	if result.Failures != 0 {
		return result, fmt.Errorf("%d path(s) could not be swept: %w", result.Failures, errors.Join(samples...))
	}
	return result, nil
}
