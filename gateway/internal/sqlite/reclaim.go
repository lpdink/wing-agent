package sqlite

import (
	"context"
	"errors"
	"fmt"
	"os"
)

const reclaimMinBytes = 64 << 20

var ErrCheckpointBusy = errors.New("SQLite WAL truncate is busy")

type ReclaimResult struct {
	BytesBefore, BytesAfter int64
	FreePagesBefore         int64
	FreePagesAfter          *int64
}

type pageReport struct {
	count, size, free int64
}

// ReclaimFreePages vacuums when at least 64 MiB and 25% of the file is free.
// A previous VACUUM may only need a checkpoint to finish reclaiming space.
func (db *DB) ReclaimFreePages(ctx context.Context) (*ReclaimResult, error) {
	if db == nil {
		return nil, nil
	}
	var result *ReclaimResult
	err := db.WithConn(ctx, DiagnosticBusyTimeout, func(q *Queries) error {
		before, err := readPageReport(ctx, q)
		if err != nil {
			return err
		}
		bytesBefore := db.fileBytes(before)
		vacuum := before.free*before.size >= reclaimMinBytes && before.free*4 >= before.count
		if !vacuum && bytesBefore-before.count*before.size < reclaimMinBytes {
			return nil
		}
		if vacuum {
			if _, err := q.ExecContext(ctx, "VACUUM"); err != nil {
				return err
			}
		}
		var busy, frames, checkpointed int
		if err := q.QueryRowContext(ctx, "PRAGMA wal_checkpoint(TRUNCATE)").Scan(&busy, &frames, &checkpointed); err != nil {
			return err
		}
		if busy != 0 {
			return fmt.Errorf("%w (%d of %d frames checkpointed)", ErrCheckpointBusy, checkpointed, frames)
		}
		result = &ReclaimResult{BytesBefore: bytesBefore, BytesAfter: db.fileBytes(before), FreePagesBefore: before.free}
		var free int64
		err = q.QueryRowContext(ctx, "PRAGMA freelist_count").Scan(&free)
		if err == nil {
			result.FreePagesAfter = &free
		}
		return err
	})
	return result, err
}

func readPageReport(ctx context.Context, q *Queries) (pageReport, error) {
	var report pageReport
	err := q.QueryRowContext(ctx, `SELECT page_count, page_size, freelist_count
		FROM pragma_page_count(), pragma_page_size(), pragma_freelist_count()`).Scan(&report.count, &report.size, &report.free)
	return report, err
}

func (db *DB) fileBytes(report pageReport) int64 {
	if stat, err := os.Stat(db.path); err == nil {
		return stat.Size()
	}
	return report.count * report.size
}
