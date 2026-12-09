package tools

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
)

type todoItem struct{ content, status, activeForm string }

func (s *builtinState) todo(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	var args struct {
		Todos []any `json:"todos"`
	}
	if err := decodeArgs(raw, &args, "todos"); err != nil {
		return Output{}, err
	}
	var normalized []todoItem
	var warnings []string
	var inProgress []int
	allDone := true
	for i, rawItem := range args.Todos {
		item, ok := rawItem.(map[string]any)
		if !ok {
			return Output{}, fmt.Errorf("todo item %d must be an object", i)
		}
		content, _ := item["content"].(string)
		content = strings.TrimSpace(content)
		if content == "" {
			warnings = append(warnings, fmt.Sprintf("Item %d: missing or empty 'content', skipped.", i))
			continue
		}
		status, _ := item["status"].(string)
		switch status {
		case "in_progress":
			inProgress = append(inProgress, len(normalized))
		case "pending", "completed":
		default:
			value := ""
			if rawStatus, ok := item["status"]; ok {
				value = unquoted(rawStatus)
			}
			warnings = append(warnings, fmt.Sprintf("Item %d ('%s'): invalid status '%s', must be one of ('pending', 'in_progress', 'completed'), skipped.", i, content, value))
			continue
		}
		activeForm := cleanText(item["activeForm"])
		if activeForm == "" {
			activeForm = content
		}
		normalized = append(normalized, todoItem{content, status, activeForm})
		allDone = allDone && status == "completed"
	}
	if len(inProgress) > 1 {
		var downgraded []string
		for _, index := range inProgress[:len(inProgress)-1] {
			normalized[index].status = "pending"
			downgraded = append(downgraded, displayRepr(normalized[index].content))
		}
		warnings = append(warnings, "Multiple in_progress tasks detected. Downgraded to pending: ["+strings.Join(downgraded, ", ")+"]. Only one task can be in_progress at a time.")
	}
	if len(normalized) == 0 {
		message := "No valid todo items provided."
		if len(warnings) > 0 {
			message += " Issues: " + strings.Join(warnings, "; ")
		}
		return Output{}, ToolError(message)
	}
	if err := ctx.Err(); err != nil {
		return Output{}, err
	}
	batchCompleted := s.updateTodos(inv.SessionID, normalized, allDone)
	message := todoFeedback(normalized, allDone)
	if len(warnings) > 0 {
		message += " " + strings.Join(warnings, "; ")
	}
	if batchCompleted >= 3 {
		message += fmt.Sprintf(" NOTE: You just marked %d tasks as completed at once. Make sure each was truly finished before closing them.", batchCompleted)
	}
	return Output{Content: message}, nil
}

func unquoted(value any) string {
	if text, ok := value.(string); ok {
		return text
	}
	return displayRepr(value)
}

func (s *builtinState) updateTodos(sessionID string, items []todoItem, allDone bool) int {
	s.todoMu.Lock()
	defer s.todoMu.Unlock()
	previous := s.todos[sessionID]
	oldStatus := make(map[string]string, len(previous))
	for _, item := range previous {
		oldStatus[item.content] = item.status
	}
	completed := 0
	for _, item := range items {
		old := oldStatus[item.content]
		if item.status == "completed" && (old == "pending" || old == "in_progress") {
			completed++
		}
	}
	if allDone {
		delete(s.todos, sessionID)
	} else {
		s.todos[sessionID] = items
	}
	return completed
}

func todoFeedback(items []todoItem, allDone bool) string {
	if allDone {
		return "All todos completed. Please provide a summary of what was accomplished to the user. If you have already provided a summary, stop and wait for the user's next instruction."
	}
	var next *todoItem
	for i, item := range items {
		if item.status == "in_progress" {
			return "Todo updated. Currently " + item.activeForm + ". Stay focused on this task."
		}
		if next == nil && item.status == "pending" {
			next = &items[i]
		}
	}
	if next != nil {
		return "Todo updated. Next task: " + next.content + ". Start it when you're ready."
	}
	return "Todos have been updated successfully."
}
