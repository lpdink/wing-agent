package app

import (
	"context"
	"path/filepath"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

func newServices(ctx context.Context, deps Dependencies) Services {
	runner := turn.New(turn.Dependencies{
		Generate:    deps.Providers.Generate,
		Resolve:     deps.resolveTurn,
		BeforeModel: func(ctx context.Context, active *session.Turn) error { return active.PrepareContext(ctx) },
		PublishStream: func(ctx context.Context, active *session.Turn, update turn.StreamUpdate) error {
			pending := make([]session.PendingTool, len(update.Pending))
			for index, tool := range update.Pending {
				pending[index] = session.PendingTool(tool)
			}
			return active.PublishStream(ctx, update.Blocks, pending, update.Events...)
		},
	})
	service := session.NewService(ctx, session.Options{
		File: deps.Storage, Config: deps.Config, Tools: deps.Tools, Run: runner.Run,
		ExpandInput: func(input string) (string, error) { return deps.Commands().ExpandInput(input) },
		OnChange:    deps.SessionChanged, OnArchiveChanged: deps.ArchiveChanged,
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
	adapter := &sessionTransport{ctx: ctx, service: service, config: deps.Config, keys: make(map[*httpapi.Client]string)}
	return Services{
		Sessions: adapter, SessionWorkspace: adapter.workspace, SessionFiles: adapter, SessionList: adapter,
		Register: adapter.register, Close: service.Close,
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
