package app

import (
	"context"
	"errors"
	"path/filepath"
	"sync"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/cacheledger"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

func newServices(ctx context.Context, deps Dependencies) Services {
	ledger := cacheledger.New(deps.DB, deps.Logger)
	library := memory.New(filepath.Join(deps.CorePath, "memory", "memory.db"), observeMemory(deps.Metrics.registry))
	memoryInstallErr := tools.InstallMemory(deps.Tools, library)
	runner := turn.New(turn.Dependencies{
		ObserveRetry: deps.Metrics.observeRetry,
		LogFailure:   deps.Metrics.logModelFailure,
		ObserveCache: cacheObserver(ledger),
		Generate:     deps.Generate,
		Resolve:      deps.resolveTurn,
		MainCallCommitted: func(ctx context.Context, active *session.Turn) {
			if err := active.MainCallCommitted(ctx); err != nil && ctx.Err() == nil {
				deps.Logger.WarnContext(ctx, "record Dream-eligible model call", "session_id", active.SessionID(), "error", err)
			}
		},
		BeforeModel: func(ctx context.Context, active *session.Turn) error { return active.PrepareContext(ctx) },
		PublishStream: func(ctx context.Context, active *session.Turn, update turn.StreamUpdate) error {
			pending := make([]session.PendingTool, len(update.Pending))
			for index, tool := range update.Pending {
				pending[index] = session.PendingTool(tool)
			}
			return active.PublishStream(ctx, update.Blocks, pending, update.Events...)
		},
	})
	service, wakes := newWakeSessionService(ctx, deps, session.Options{
		File: deps.Storage, Config: deps.Config, Tools: deps.Tools, Logger: deps.Logger,
		Run:             deps.Metrics.runTurn(runner.Run),
		RunAside:        deps.bindAside(runner),
		RunDream:        runMemoryDream(memory.NewDreamer(library, deps.Logger, observeDreamNotes(deps.Metrics.registry))),
		OnDreamStarted:  func() { deps.Metrics.registry.Add(metrics.DreamStarted, 1) },
		OnDreamFinished: func(outcome string) { deps.Metrics.registry.Add(metrics.DreamFinished, 1, outcome) },
		OnEvent:         deps.Metrics.onEvent, OnEventFanout: deps.Metrics.observeEventFanout,
		OnCreate: func(id string, meta storage.Metadata) {
			ledger.Clear(ctx, id)
			deps.Metrics.onCreate(id, meta)
		},
		OnEvict:             deps.Metrics.onEvict,
		OnWorkerStall:       func(string) { deps.Metrics.registry.RecordError("worker", "undead") },
		OnArchiveRecovery:   func() { deps.Metrics.registry.RecordError("store", "write_uncertain") },
		OnCompactionOutcome: deps.Metrics.registry.RecordCompaction,
		ExpandInput: func(input string) (string, error) {
			expanded, err := deps.Commands().ExpandInput(input)
			if err != nil {
				deps.Logger.Warn("read registered prompt command", "error", err)
				return input, nil
			}
			return expanded, nil
		},
		OnChange: deps.SessionChanged, OnArchiveChanged: deps.ArchiveChanged,
		OnArchive: func(id string, automatic bool) {
			trigger := "manual"
			if automatic {
				trigger = "auto"
			}
			deps.Metrics.registry.Add(metrics.SessionsArchived, 1, trigger)
			ledger.Clear(ctx, id)
		},
		OnHydrate: func(elapsed time.Duration) {
			deps.Metrics.registry.Observe(metrics.SessionHydration, elapsed.Seconds())
			deps.Metrics.registry.Add(metrics.SessionHydrations, 1)
		},
		Summarize: func(ctx context.Context, request session.CompactRequest) (session.Summary, error) {
			return deps.Metrics.summarize(ctx, runner, request, deps.turnBinding(request.SessionID, request.Execution))
		},
	})
	deps.Metrics.eventSubscribers = service.EventSubscriberCount
	deps.Metrics.wakeMetrics = wakes.Metrics
	deps.Metrics.sessions = func(ctx context.Context) (metrics.SessionReadout, error) {
		live, err := service.LiveStats(ctx)
		return metrics.SessionReadout(live), err
	}
	adapter := &sessionTransport{ctx: ctx, service: service, config: deps.Config}
	var jobs sessionJobs
	return Services{
		Sessions: adapter, SessionWorkspace: adapter.workspace, SessionFiles: adapter, SessionList: adapter,
		Register: func(router *httpapi.Router) {
			adapter.register(router)
			wakes.register(router)
			registerCacheRoutes(router, ledger, service.ResolveSession)
			registerMemoryRoutes(router, library)
		},
		Start: func(ctx context.Context, config *settings.Config) error {
			if memoryInstallErr != nil {
				return memoryInstallErr
			}
			if _, err := service.ListArchived(ctx); err != nil && ctx.Err() == nil {
				deps.Logger.WarnContext(ctx, "reconcile archive index", "error", err)
			}
			if idle := config.Values().Memory.DreamIdleSeconds; idle != nil {
				service.SetDreamIdle(dreamIdleDuration(*idle))
			}
			wakes.Start(ctx)
			jobs.start(ctx, config, deps, service, library)
			return nil
		},
		Drain: func(grace context.Context) error {
			service.StopDreaming(context.WithoutCancel(grace))
			return drainSessionWork(grace, &jobs, wakes)
		},
		Close:           func(ctx context.Context) error { return errors.Join(service.Close(ctx), library.Close()) },
		ReloadResources: func(ctx context.Context, _ *settings.Config) error { return service.ReloadResources(ctx) },
	}
}

// Drain background work before closing wake admission. A wake stop deadline
// triggers cancellation, then a second stop joins its durable settlement.
func drainSessionWork(grace context.Context, jobs *sessionJobs, wakes wakeRoutes) error {
	settlement := context.WithoutCancel(grace)
	jobsErr := jobs.stop(settlement)
	wakeErr := wakes.Stop(grace)
	if wakeErr != nil && errors.Is(wakeErr, grace.Err()) {
		wakeErr = wakes.Stop(settlement)
	}
	return errors.Join(jobsErr, wakeErr)
}

func (d Dependencies) resolveTurn(ctx context.Context, current *session.Turn) (turn.Binding, error) {
	execution, err := current.Execution(ctx)
	if err != nil {
		return turn.Binding{}, err
	}
	binding := d.turnBinding(current.SessionID(), execution)
	binding.Invocation.EmitMemoryNotice = func(message string) {
		if err := current.Emit(ctx, "notice", map[string]any{"level": "warning", "message": message}); err != nil && ctx.Err() == nil {
			d.Logger.WarnContext(ctx, "publish memory tool notice", "error", err)
		}
	}
	binding.Invocation.SetYolo = func(yolo bool) {
		if err := current.SetYolo(ctx, yolo); err != nil && ctx.Err() == nil {
			d.Logger.ErrorContext(ctx, "set session tool permissions", "error", err)
		}
	}
	return binding, nil
}

func (d Dependencies) turnBinding(id string, execution session.Execution) turn.Binding {
	cfg := d.Config()
	values := cfg.Values()
	model := execution.Model
	invocation := tools.Invocation{
		SessionID: id, CWD: execution.WorkDir, Yolo: execution.Yolo, ModelID: model.ID,
		Media:       execution.Media,
		OnToolError: func(kind string) { d.Metrics.registry.RecordError("tool", kind) },
		Images:      toolImageCodec, TempDir: filepath.Join(d.CorePath, "tmp"),
		Model: model.Name, Vision: model.Spec.Capabilities.Vision, ImageMaxBytes: int64(values.Images.MaxBytes),
		ImageMaxEdge: int64(values.Images.MaxEdge),
	}
	for _, item := range values.Providers {
		if _, ok := item.LookupModel(model.Name); !ok {
			continue
		}
		entry := tools.ModelProvider{Name: item.Name}
		for _, sibling := range item.Models {
			if sibling.Capabilities.Vision && sibling.Name != model.Name {
				entry.VisionSibling = sibling.Name
				break
			}
		}
		invocation.ModelProviders = append(invocation.ModelProviders, entry)
	}
	binding := turn.Binding{
		Model: model.Name, Provider: model.ProviderName, IdentifyModel: cfg.Identify, Logger: d.Logger,
		Thinking: execution.Thinking, Effort: execution.Effort, System: execution.System, SystemCache: execution.SystemCache,
		Declarations: execution.Declarations, Invocation: invocation,
		Media: provider.MediaAccess{Read: execution.Media.Read, Path: execution.Media.Path},
		MediaPolicy: &media.Policy{MaxImages: values.Images.MaxImages, CountQuantum: values.Images.CountQuantum,
			RequestBudgetBytes: int64(values.Images.RequestBudgetBytes), EvictQuantumBytes: int64(values.Images.EvictQuantumBytes)},
		Limits: execution.Limits, MaxTurns: execution.MaxTurns, Steer: execution.Steer,
		GenerationRetry: d.generationRetry(cfg, model.ProviderName),
	}
	truncate := values.ToolResultTruncate
	binding.Invocation.BashCapture = &tools.BashCaptureLimits{MaxLength: -1, KeepChars: truncate.KeepChars}
	if truncate.MaxLength != nil {
		binding.Invocation.BashCapture.MaxLength = *truncate.MaxLength
		binding.Truncation = &turn.Truncation{TempDir: invocation.TempDir,
			MaxLength: *truncate.MaxLength, KeepChars: truncate.KeepChars}
	}
	return binding
}

func (d Dependencies) generationRetry(cfg *settings.Config, name string) *turn.RetryPolicy {
	if d.RetryLimits != nil {
		if retries, delay, ok := d.RetryLimits(name); ok {
			return &turn.RetryPolicy{MaxRetries: retries, MaxDelay: delay}
		}
	}
	if declared, ok := cfg.LookupProvider(name); ok {
		return &turn.RetryPolicy{MaxRetries: declared.MaxRetries, MaxDelay: seconds(declared.MaxRetryDelay)}
	}
	return nil
}

var toolImageCodec = tools.ImageCodec{
	Inspect: func(data []byte) tools.ImageHeader {
		mime := media.SniffImageMIME(data)
		width, height, _ := media.ImageDimensions(data, mime)
		return tools.ImageHeader{MIME: mime, ID: media.ID(data), Width: width, Height: height,
			AppleCgBI: media.IsAppleCgBIPNG(data)}
	},
	FormatSize: media.FormatSize, Envelope: media.ImageEnvelope,
}

// sessionJobs keeps restart-scoped schedules and reads live age thresholds on
// each tick. Close joins the jobs before the session registry is drained.
type sessionJobs struct {
	cancel context.CancelFunc
	done   chan struct{}
}

func (j *sessionJobs) start(ctx context.Context, config *settings.Config, deps Dependencies, service *session.Service, library *memory.Store) {
	ctx, j.cancel = context.WithCancel(ctx)
	j.done = make(chan struct{})
	boot := config.Values().Sessions
	var running sync.WaitGroup
	deps.StartStorageJobs(ctx, &running)
	if config.Values().Memory.IndexHistory {
		library.SetHistoryIndex(true)
		running.Go(func() { runMemoryIndex(ctx, deps, library, deps.Storage.OpenHistoryForTrace) })
	}
	const daily = 24 * time.Hour
	running.Go(func() { periodic(ctx, 0, daily, func() { deps.Metrics.backfillCatalog(ctx) }) })
	running.Go(func() { periodic(ctx, 15*time.Second, daily, func() { deps.Metrics.rebuildUsageRollup(ctx) }) })
	running.Go(func() { periodic(ctx, 15*time.Second, daily, func() { deps.Metrics.reclaimDatabase(ctx) }) })
	running.Go(func() {
		interval := seconds(boot.Eviction.SweepIntervalSeconds)
		periodic(ctx, interval, interval, func() {
			started := time.Now()
			eviction := deps.Config().Values().Sessions.Eviction
			if eviction.Enabled {
				service.EvictIdle(ctx, seconds(eviction.IdleTTLSeconds))
			}
			deps.Metrics.observeBackgroundJob(ctx, "session-eviction", started, nil)
		})
	})
	running.Go(func() {
		periodic(ctx, seconds(boot.Archive.StartupDelaySeconds), seconds(boot.Archive.SweepIntervalSeconds), func() {
			started := time.Now()
			idleDays := deps.Config().Values().Sessions.Archive.IdleDays
			var err error
			if idleDays > 0 {
				_, err = service.ArchiveIdle(ctx, seconds(idleDays*86400))
			}
			if err != nil && ctx.Err() == nil {
				deps.Logger.ErrorContext(ctx, "archive stale sessions", "error", err)
			}
			deps.Metrics.observeBackgroundJob(ctx, "session-archive", started, err)
		})
	})
	go func() {
		running.Wait()
		close(j.done)
	}()
}

func (j *sessionJobs) stop(ctx context.Context) error {
	if j.cancel == nil {
		return nil
	}
	j.cancel()
	select {
	case <-j.done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func periodic(ctx context.Context, first, interval time.Duration, run func()) {
	if interval <= 0 {
		return
	}
	timer := time.NewTimer(first)
	defer timer.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-timer.C:
			run()
			timer.Reset(interval)
		}
	}
}
