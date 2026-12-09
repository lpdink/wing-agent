package app

import (
	"context"
	"path/filepath"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

func newServices(ctx context.Context, deps Dependencies) Services {
	runner := turn.New(turn.Dependencies{
		Generate: deps.Providers.Generate,
		Resolve:  deps.resolveTurn,
	})
	service := session.NewService(ctx, session.Options{
		File: deps.Storage, Config: deps.Config, Tools: deps.Tools, Run: runner.Run,
		ExpandInput: func(input string) (string, error) { return deps.Commands().ExpandInput(input) },
	})
	adapter := &sessionTransport{ctx: ctx, service: service, config: deps.Config, keys: make(map[*httpapi.Client]string)}
	return Services{
		Sessions: adapter, SessionWorkspace: adapter.workspace,
		Register: adapter.register, Close: service.Close,
	}
}

func (d Dependencies) resolveTurn(ctx context.Context, current *session.Turn) (turn.Binding, error) {
	execution, err := current.Execution(ctx)
	if err != nil {
		return turn.Binding{}, err
	}
	cfg := d.Config()
	values := cfg.Values()
	model := execution.Model
	invocation := tools.Invocation{
		SessionID: current.SessionID(), CWD: execution.Workspace, Yolo: execution.Yolo,
		BashRules: d.BashRules(), Media: execution.Media,
		Images: toolImageCodec, TempDir: filepath.Join(d.CorePath, "tmp"),
		Model: model.Name, Vision: model.Spec.Capabilities.Vision, ImageMaxBytes: int64(values.Images.MaxBytes),
		EmitDiff: func(diff tools.Diff) {
			if err := current.Emit(ctx, "diff_content", diff); err != nil && ctx.Err() == nil {
				d.Logger.ErrorContext(ctx, "publish tool diff", "error", err)
			}
		},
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
	return binding, nil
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
