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
	"github.com/lpdink/wing-agent/gateway/internal/observability/logging"
	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

func newServices(ctx context.Context, deps Dependencies) Services {
	ledger := cacheledger.New(deps.DB, deps.Logger)
	runner := turn.New(turn.Dependencies{
		ObserveRetry: deps.Metrics.observeRetry,
		ObserveCache: cacheObserver(ledger),
		Generate:     deps.Generate,
		Resolve:      deps.resolveTurn,
		BeforeModel:  func(ctx context.Context, active *session.Turn) error { return active.PrepareContext(ctx) },
		PublishStream: func(ctx context.Context, active *session.Turn, update turn.StreamUpdate) error {
			pending := make([]session.PendingTool, len(update.Pending))
			for index, tool := range update.Pending {
				pending[index] = session.PendingTool(tool)
			}
			return active.PublishStream(ctx, update.Blocks, pending, update.Events...)
		},
	})
	service, wakes := newWakeSessionService(ctx, deps, session.Options{
		File: deps.Storage, Config: deps.Config, Tools: deps.Tools,
		Run: func(ctx context.Context, active *session.Turn) session.Result {
			ctx = logging.WithCorrelation(ctx, logging.Correlation{SessionID: active.SessionID(), RequestID: active.RequestID})
			return runner.Run(ctx, active)
		},
		OnEvent: deps.Metrics.onEvent,
		ExpandInput: func(input string) (string, error) {
			expanded, err := deps.Commands().ExpandInput(input)
			if err != nil {
				deps.Logger.Warn("read registered prompt command", "error", err)
				return input, nil
			}
			return expanded, nil
		},
		OnChange: deps.SessionChanged, OnArchiveChanged: deps.ArchiveChanged,
		OnArchive: func(id string) { ledger.Clear(ctx, id) },
		Summarize: func(ctx context.Context, request session.CompactRequest) (session.Summary, error) {
			reply, err := runner.Summarize(ctx, turn.CompactRequest{SessionID: request.SessionID,
				Binding: deps.turnBinding(request.SessionID, request.Execution), Work: request.Work, Instruction: request.Instruction})
			summary := session.Summary{Text: reply.Text, DurationMS: reply.Duration.Milliseconds()}
			if reply.Usage != nil {
				summary.Usage = *reply.Usage
			}
			return summary, err
		},
	})
	deps.Metrics.sessions = func(ctx context.Context) (metrics.SessionReadout, error) {
		live, err := service.LiveStats(ctx)
		return metrics.SessionReadout(live), err
	}
	adapter := &sessionTransport{ctx: ctx, service: service, config: deps.Config, keys: make(map[*httpapi.Client]string)}
	var jobs sessionJobs
	return Services{
		Sessions: adapter, SessionWorkspace: adapter.workspace, SessionFiles: adapter, SessionList: adapter,
		Register: func(router *httpapi.Router) {
			adapter.register(router)
			wakes.register(router)
			registerCacheRoutes(router, ledger, service.ResolveSession)
		},
		Start: func(ctx context.Context, config *settings.Config) error {
			wakes.Start(ctx)
			jobs.start(ctx, config, deps, service)
			return nil
		},
		Close: func(ctx context.Context) error {
			jobsErr := jobs.stop(ctx)
			wakeErr := wakes.Stop(ctx)
			return errors.Join(jobsErr, wakeErr, service.Close(ctx))
		},
		ReloadResources: func(ctx context.Context, _ *settings.Config) error { return service.ReloadResources(ctx) },
	}
}

func (d Dependencies) resolveTurn(ctx context.Context, current *session.Turn) (turn.Binding, error) {
	execution, err := current.Execution(ctx)
	if err != nil {
		return turn.Binding{}, err
	}
	binding := d.turnBinding(current.SessionID(), execution)
	binding.Invocation.EmitDiff = func(diff tools.Diff) {
		if err := current.Emit(ctx, "diff_content", diff); err != nil && ctx.Err() == nil {
			d.Logger.ErrorContext(ctx, "publish tool diff", "error", err)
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
		SessionID: id, CWD: execution.WorkDir, Yolo: execution.Yolo,
		BashRules: d.BashRules(), Media: execution.Media,
		Images: toolImageCodec, TempDir: filepath.Join(d.CorePath, "tmp"),
		Model: model.Name, Vision: model.Spec.Capabilities.Vision, ImageMaxBytes: int64(values.Images.MaxBytes),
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
		Model: model.Name, Provider: model.ProviderName,
		Thinking: execution.Thinking, Effort: execution.Effort, System: execution.System, SystemCache: execution.SystemCache,
		Declarations: execution.Declarations, Tools: execution.Tools, Invocation: invocation,
		Media: provider.MediaAccess{Read: execution.Media.Read, Path: execution.Media.Path},
		MediaPolicy: &media.Policy{MaxImages: values.Images.MaxImages, CountQuantum: values.Images.CountQuantum,
			RequestBudgetBytes: int64(values.Images.RequestBudgetBytes), EvictQuantumBytes: int64(values.Images.EvictQuantumBytes)},
		Limits: execution.Limits, MaxTurns: execution.MaxTurns, Steer: execution.Steer,
	}
	if config, ok := cfg.LookupProvider(model.ProviderName); ok {
		binding.GenerationRetry = &turn.RetryPolicy{MaxRetries: config.MaxRetries, MaxDelay: seconds(config.MaxRetryDelay)}
	}
	if truncate := values.ToolResultTruncate; truncate.MaxLength != nil {
		binding.Truncation = &turn.Truncation{TempDir: filepath.Join(d.CorePath, "tmp"),
			MaxLength: *truncate.MaxLength, KeepChars: truncate.KeepChars}
	}
	return binding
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

func (j *sessionJobs) start(ctx context.Context, config *settings.Config, deps Dependencies, service *session.Service) {
	ctx, j.cancel = context.WithCancel(ctx)
	j.done = make(chan struct{})
	boot := config.Values().Sessions
	var running sync.WaitGroup
	running.Go(func() { deps.Metrics.registry.RunHeartbeat(ctx) })
	running.Go(func() {
		interval := seconds(boot.Eviction.SweepIntervalSeconds)
		periodic(ctx, interval, interval, func() {
			eviction := deps.Config().Values().Sessions.Eviction
			if eviction.Enabled {
				for _, id := range service.EvictIdle(ctx, seconds(eviction.IdleTTLSeconds)) {
					loggerCtx := logging.WithCorrelation(ctx, logging.Correlation{SessionID: id})
					deps.Logger.DebugContext(loggerCtx, "session evicted", logging.SessionEvicted.Attr())
				}
			}
		})
	})
	running.Go(func() {
		first := true
		periodic(ctx, seconds(boot.Archive.StartupDelaySeconds), seconds(boot.Archive.SweepIntervalSeconds), func() {
			if first {
				first = false
				if _, err := service.ListArchived(ctx); err != nil && ctx.Err() == nil {
					deps.Logger.WarnContext(ctx, "reconcile archive index", "error", err)
				}
			}
			idleDays := deps.Config().Values().Sessions.Archive.IdleDays
			if idleDays <= 0 {
				return
			}
			if _, err := service.ArchiveIdle(ctx, seconds(idleDays*86400)); err != nil && ctx.Err() == nil {
				deps.Logger.ErrorContext(ctx, "archive stale sessions", "error", err)
			}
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
