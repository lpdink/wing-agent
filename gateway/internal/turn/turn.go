// Package turn runs one model and tool conversation through a session owner.
package turn

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"slices"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

// Binding is an immutable view of the current session execution options.
// Declarations come from the session's declared tool set, while Tools are
// the executable bindings at the time of resolution.
type Binding struct {
	Model           string
	Provider        string
	Thinking        *bool
	Effort          *string
	System          conversation.SystemPrompt
	SystemCache     []conversation.SystemCachePart
	Declarations    []conversation.ToolDeclaration
	Tools           tools.Snapshot
	Invocation      tools.Invocation
	Logger          *slog.Logger
	Media           provider.MediaAccess
	MediaPolicy     *media.Policy
	Limits          *conversation.CompactLimits
	MaxTurns        *int
	Steer           bool
	GenerationRetry *RetryPolicy
	Truncation      *Truncation
}

// RetryPolicy is the semantic generation retry budget. A nil policy uses
// the default provider configuration. Zero retries or delay are explicit.
type RetryPolicy struct {
	MaxRetries int
	MaxDelay   time.Duration
}

// Truncation controls the model-facing copy of full live tool results.
type Truncation struct {
	TempDir   string
	MaxLength int
	KeepChars int
}

// Dependencies provides live execution binding and the leased provider call.
// Generate invokes its frame callback synchronously, as provider.Pool does.
type Dependencies struct {
	Resolve       func(context.Context, *session.Turn) (Binding, error)
	Generate      func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error)
	BeforeModel   func(context.Context, *session.Turn) error
	PublishStream func(context.Context, *session.Turn, StreamUpdate) error
	ObserveCache  func(context.Context, CacheCall) CacheAttribution
	ObserveRetry  func(context.Context, provider.Retry)
	LogFailure    func(context.Context, ModelFailure)
	// MainCallCommitted reports an authoritative completion with a settled tool batch.
	MainCallCommitted func(context.Context, *session.Turn)
}

// StreamUpdate identifies the exact snapshot cut associated with these live
// events. Pending tools remain outside the assistant's durable block list.
type StreamUpdate struct {
	Blocks  []conversation.Block
	Pending []provider.PendingTool
	Events  []session.Event
}

func (r *Runner) publishStream(ctx context.Context, active *session.Turn, update StreamUpdate) error {
	if r.deps.PublishStream != nil {
		return r.deps.PublishStream(ctx, active, update)
	}
	return active.EmitBlocks(ctx, update.Blocks, update.Events...)
}

type Runner struct{ deps Dependencies }

func New(deps Dependencies) *Runner { return &Runner{deps: deps} }

// Run implements session.RunTurn. All commits and event publication go
// through the active execution's handle.
func (r *Runner) Run(ctx context.Context, active *session.Turn) session.Result {
	result := session.Result{Subtype: "success"}
	if err := r.run(ctx, active, &result); err != nil {
		result.Err = err
		if result.Subtype == "success" {
			result.Subtype = "error_during_execution"
		}
	}
	return result
}

func (r *Runner) run(ctx context.Context, active *session.Turn, result *session.Result) error {
	if err := active.CommitInput(ctx); err != nil {
		return err
	}
	for {
		binding, err := r.deps.Resolve(ctx, active)
		if err != nil {
			return err
		}
		if limit := binding.MaxTurns; limit != nil && result.Rounds >= *limit {
			result.Subtype = "error_max_turns"
			return maxTurnsError(*limit)
		}
		message, confirmed, err := r.generate(ctx, active, binding, result)
		if err != nil {
			return err
		}
		message.Timestamp = time.Now().Local().Format("2006-01-02T15:04:05.000000")
		if text := message.Text(); text != "" {
			result.Text = text
		}
		calls := message.ToolCalls()
		if err := validateCallIDs(calls); err != nil {
			return err
		}
		if err := active.Emit(ctx, "assistant_turn", AssistantEvent(message, binding.Model, eventID())); err != nil && ctx.Err() == nil {
			return err
		}
		var toolsOut []conversation.Message
		if len(calls) != 0 {
			current, resolveErr := r.deps.Resolve(ctx, active)
			if resolveErr != nil && ctx.Err() == nil {
				if binding.Tools.HasScopedTools() {
					// Settle streamed cards without committing an unexecuted assistant batch.
					out := tools.Result{Output: tools.Output{Content: "Tool not executed: " + resolveErr.Error()}}
					for _, call := range calls {
						emitToolResult(context.WithoutCancel(ctx), active, binding.Model, call, out, false)
					}
				}
				return resolveErr
			}
			// Model and cwd are the facts captured when this assistant call began.
			current.Invocation.Model = binding.Model
			current.Invocation.CWD = ""
			if message.Workspace != nil {
				current.Invocation.CWD = *message.Workspace
			}
			toolsOut = executeTools(ctx, active, binding.Model, current, calls)
		}
		if err := active.Commit(context.WithoutCancel(ctx), append([]conversation.Message{message}, toolsOut...)); err != nil {
			return err
		}
		if err := ctx.Err(); err != nil {
			if len(calls) != 0 {
				return errors.Join(err, active.ReportContextStats(context.WithoutCancel(ctx)))
			}
			return err
		}
		if r.deps.MainCallCommitted != nil && confirmed && toolResultsMatch(calls, toolsOut) {
			r.deps.MainCallCommitted(ctx, active)
		}
		if len(calls) != 0 {
			binding, err = r.deps.Resolve(ctx, active)
			if err != nil {
				return err
			}
			if binding.Steer && (binding.MaxTurns == nil || result.Rounds+1 < *binding.MaxTurns) {
				if _, err := active.Steer(ctx); err != nil {
					return err
				}
			}
		}
		if err := active.ReportContextStats(ctx); err != nil {
			return err
		}
		result.Rounds++
		if len(calls) == 0 {
			return nil
		}
	}
}

// Feedback waiters are keyed by tool call ID. Validate the entire batch before any dispatch.
func validateCallIDs(calls []conversation.ToolCall) error {
	seen := make(map[string]struct{}, len(calls))
	for _, call := range calls {
		if strings.TrimSpace(call.ID) == "" {
			return errors.New("model returned an empty tool call ID")
		}
		if _, duplicate := seen[call.ID]; duplicate {
			return errors.New("model returned a duplicate tool call ID in one batch")
		}
		seen[call.ID] = struct{}{}
	}
	return nil
}

func toolResultsMatch(calls []conversation.ToolCall, results []conversation.Message) bool {
	if len(calls) != len(results) {
		return false
	}
	for i, call := range calls {
		if results[i].ToolCallID != call.ID {
			return false
		}
	}
	return true
}

func (binding Binding) call(id string, messages []conversation.Message, stream bool) provider.Call {
	declarations := make([]json.RawMessage, 0, len(binding.Declarations))
	for _, tool := range binding.Declarations {
		declarations = append(declarations, tool.OpenAI)
	}
	var cacheParts []provider.CacheSegment
	for _, part := range binding.SystemCache {
		segment := provider.CacheSegment{Label: part.Label, SHA: part.SHA, Chars: part.Chars}
		if source := part.Source; source != nil {
			segment.Src = &provider.CacheSource{Path: source.Path, Size: source.Size}
			if source.Mtime != "" {
				segment.Src.MTime = &source.Mtime
			}
		}
		cacheParts = append(cacheParts, segment)
	}
	return provider.Call{
		Model: binding.Model, Messages: messages, Tools: declarations, SessionID: id, Stream: stream,
		Thinking: binding.Thinking, ReasoningEffort: binding.Effort, Media: binding.Media,
		MediaPolicy: binding.MediaPolicy, Vision: binding.Invocation.Vision, ProbeCache: !binding.Tools.HasScopedTools(), CacheParts: cacheParts,
	}
}

func modelWindow(system conversation.SystemPrompt, history []conversation.Message) []conversation.Message {
	return slices.Concat([]conversation.Message{system.Compose()}, history)
}
