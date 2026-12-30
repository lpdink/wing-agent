package turn

import (
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"regexp"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

type toolCompletion struct {
	index        int
	result       tools.Result
	err          error
	hint         string
	writeStarted time.Time
}

func executeTools(ctx context.Context, active *session.Turn, model string, binding Binding, calls []conversation.ToolCall) []conversation.Message {
	completed := make(chan toolCompletion, len(calls))
	launched := 0
	cancelled := make(chan time.Time, 1)
	stopClock := context.AfterFunc(ctx, func() { cancelled <- time.Now() })
	defer stopClock()
	for index, call := range calls {
		if ctx.Err() != nil {
			break
		}
		// Publish starts in model order, then let each tool run independently.
		if err := active.Emit(ctx, "tool_call", ToolCallEvent(call)); err != nil {
			continue
		}
		launched++
		go func() {
			completion := toolCompletion{index: index}
			completion.result, completion.err = executeTool(ctx, active, binding, call, index, func(hint string) {
				completion.hint = hint
				completion.writeStarted = time.Now()
			})
			completed <- completion
		}()
	}
	settlement := context.WithoutCancel(ctx)
	messages := make([]conversation.Message, len(calls))
	var hints map[int]toolCompletion
	for range launched {
		completion := <-completed
		if completion.err != nil {
			if completion.hint != "" && ctx.Err() != nil {
				if hints == nil {
					hints = make(map[int]toolCompletion)
				}
				hints[completion.index] = completion
			}
			continue
		}
		call := calls[completion.index]
		emitToolResult(settlement, active, model, call, completion.result, false)
		messages[completion.index] = toolMessage(call, completion.result, binding.Truncation)
	}
	var interruptedAt time.Time
	if len(hints) != 0 {
		interruptedAt = <-cancelled
	}
	for index, call := range calls {
		if messages[index].Role != "" {
			continue
		}
		out := InterruptedResult()
		if completion, ok := hints[index]; ok {
			out.Content = completion.hint + "\n" + out.Content
			out.DurationMS = new(max(0, interruptedAt.Sub(completion.writeStarted).Milliseconds()))
			_ = active.Emit(settlement, "notice", fields{"level": "warning", "message": completion.hint})
		}
		emitToolResult(settlement, active, model, call, out, true)
		messages[index] = toolMessage(call, out, nil)
	}
	return messages
}

var noticeCallID = regexp.MustCompile(`^[a-zA-Z0-9_-]{1,64}$`)

func executeTool(ctx context.Context, active *session.Turn, binding Binding, call conversation.ToolCall, index int, setHint func(string)) (tools.Result, error) {
	if err := ctx.Err(); err != nil {
		return tools.Result{}, err
	}
	inv := binding.Invocation
	inv.SessionID, inv.CallID = active.SessionID(), call.ID
	inv.SetInterruptionHint = setHint
	inv.Ask = askAdapter{active}
	// Edit publishes one diff per match after writing the file. Report the
	// least certain outcome once, without changing the tool result.
	var diffWarning string
	inv.EmitDiff = func(diff tools.Diff) {
		err := active.Emit(ctx, "diff_content", diff)
		switch {
		case err == nil:
			return
		case errors.Is(err, session.ErrUncertainHistory):
			diffWarning = "文件已写入，但变更记录的保存结果未知。"
		case errors.Is(err, context.Canceled), errors.Is(err, context.DeadlineExceeded):
			return
		case diffWarning == "":
			diffWarning = "文件已写入，但变更记录保存失败。"
		}
		cmp.Or(binding.Logger, slog.Default()).ErrorContext(ctx, "publish tool diff",
			"session_id", active.SessionID(), "tool_call_id", call.ID, "error", err)
	}
	inv.MeasureBash = func(timeout time.Duration) func() {
		start := time.Now()
		toolTiming(ctx, active, call.ID, timeout, 0, true)
		return func() { toolTiming(ctx, active, call.ID, timeout, time.Since(start), false) }
	}
	var argumentsError string
	if call.ArgumentsError != nil {
		argumentsError = *call.ArgumentsError
	}
	admitted, err := active.ResolveTool(ctx, call.Name, session.ToolAdmission{Tools: binding.Tools, Yolo: inv.Yolo})
	if err != nil {
		return tools.Result{}, err
	}
	inv.Yolo = admitted.Yolo
	result, err := admitted.Tools.Execute(ctx, inv, tools.Call{Name: call.Name, Arguments: call.Arguments, ArgumentsError: argumentsError})
	if diffWarning != "" {
		id := call.ID
		if !noticeCallID.MatchString(id) {
			id = fmt.Sprintf("#%d", index+1)
		}
		message := fmt.Sprintf("%s (%s) %s", call.Name, id, diffWarning)
		_ = active.Emit(context.WithoutCancel(ctx), "notice", fields{"level": "warning", "message": message})
	}
	return result, err
}

func toolTiming(ctx context.Context, active *session.Turn, id string, timeout, elapsed time.Duration, running bool) {
	if ctx.Err() != nil {
		return
	}
	_ = active.Emit(ctx, "tool_execution_timing", ToolTimingEvent(id, timeout, elapsed, running))
}

func ToolCallEvent(call conversation.ToolCall) fields {
	return fields{"tool_name": call.Name, "tool_args": call.Arguments, "tool_call_id": call.ID}
}

func ToolTimingEvent(id string, timeout, elapsed time.Duration, running bool) fields {
	return fields{
		"tool_call_id": id, "timing": fields{"elapsed_ms": elapsed.Milliseconds(), "running": running, "timeout_secs": timeout.Seconds()},
	}
}

type askAdapter struct{ active *session.Turn }

func (a askAdapter) Ask(ctx context.Context, callID string, questions []tools.Question, timeout time.Duration) (string, error) {
	raw, err := json.Marshal(questions)
	if err != nil {
		return "", err
	}
	return a.active.Ask(ctx, callID, raw, timeout)
}

func toolMessage(call conversation.ToolCall, out tools.Result, truncate *Truncation) conversation.Message {
	text := out.Content
	if truncate != nil {
		text = tools.Truncate(text, truncate.TempDir, truncate.MaxLength, truncate.KeepChars)
	}
	return conversation.Message{Role: conversation.RoleTool, ToolCallID: call.ID, Content: &text, Media: out.Media, ToolSuccess: &out.Success}
}

func emitToolResult(ctx context.Context, active *session.Turn, model string, call conversation.ToolCall, out tools.Result, interrupted bool) {
	_ = active.Emit(ctx, "tool_call_result", ToolCallResultEvent(model, call, out))
	_ = active.Emit(ctx, "tool_result_turn", ToolResultTurnEvent(call, out, interrupted, eventID()))
}

func ToolCallResultEvent(model string, call conversation.ToolCall, out tools.Result) fields {
	media := make([]conversation.ReplayMediaRef, 0, len(out.Media))
	for _, ref := range out.Media {
		media = append(media, conversation.ReplayMediaRef(ref))
	}
	data := fields{
		"tool_name": call.Name, "tool_args": call.Arguments, "tool_call_id": call.ID, "tool_result": out.Content,
		"tool_success": out.Success, "model": model, "tool_media": media,
	}
	if out.DurationMS != nil {
		data["duration_ms"] = *out.DurationMS
	}
	return data
}

func ToolResultTurnEvent(call conversation.ToolCall, out tools.Result, interrupted bool, uuid string) fields {
	result := fields{
		"uuid": uuid, "tool_use_id": call.ID, "tool_name": call.Name, "content": out.Content, "is_error": !out.Success,
	}
	if interrupted {
		result["interrupted"] = true
	}
	return result
}
