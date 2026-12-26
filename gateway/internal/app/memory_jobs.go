package app

import (
	"context"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
)

// runMemoryIndex is a restart-scoped session job, using the store's confirmed
// history snapshot and the same job lifecycle as archive and eviction.
func runMemoryIndex(ctx context.Context, deps Dependencies, library *memory.Store, open memory.OpenHistory) {
	var index *memory.Indexer
	defer func() {
		if index != nil {
			if err := index.Close(); err != nil {
				deps.Logger.Warn("Close memory trace index", "error", err)
			}
		}
	}()
	periodic(ctx, 0, 5*time.Second, func() {
		started := time.Now()
		var err error
		if index == nil {
			index, err = memory.NewIndexer(library, deps.SessionsPath, open, deps.Logger, func(field string, ratio float64) {
				deps.Metrics.registry.Set(metrics.MemoryTraceAttribution, ratio, field)
			})
		}
		if err != nil {
			library.SetTraceWarnings([]string{memory.LaggingWarning, "轨迹索引暂时无法扫描历史，将重试"})
			deps.Logger.WarnContext(ctx, "Open memory trace index", "error", err)
		} else {
			err = index.Step(ctx)
		}
		deps.Metrics.observeBackgroundJob(ctx, "memory-trace", started, err)
	})
}
