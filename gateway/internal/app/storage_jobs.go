package app

import (
	"context"
	"sync"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

const (
	archiveCompressStartupDelay = 30 * time.Second
	archiveCompressInterval     = time.Minute
	spillRetentionInterval      = 6 * time.Hour
)

// StartStorageJobs attaches storage maintenance to the gateway's job lifetime.
func (d Dependencies) StartStorageJobs(ctx context.Context, running *sync.WaitGroup) {
	running.Go(func() {
		periodic(ctx, archiveCompressStartupDelay, archiveCompressInterval, func() {
			d.runArchiveCompression(ctx)
		})
	})
	running.Go(func() {
		periodic(ctx, 0, spillRetentionInterval, func() {
			d.runSpillRetention(ctx)
		})
	})
}

func (d Dependencies) runArchiveCompression(ctx context.Context) {
	started := time.Now()
	count, err := d.Storage.CompressArchived(ctx, storage.ArchiveCompressLimit)
	if count != 0 {
		d.Logger.InfoContext(ctx, "Compressed archived histories", "count", count)
	}
	if err != nil && ctx.Err() == nil {
		d.Logger.WarnContext(ctx, "Could not scan archived histories", "error", err)
	}
	d.Metrics.observeBackgroundJob(ctx, "archive-compress", started, err)
}

func (d Dependencies) runSpillRetention(ctx context.Context) {
	started := time.Now()
	_, err := storage.SweepSpills(ctx, d.CorePath, started, d.Logger)
	d.Metrics.observeBackgroundJob(ctx, "spill-retention", started, err)
}
