package wake

import (
	"fmt"
	"strings"
)

func truncate(text string, limit int, suffix string) string {
	for i := range text {
		if limit == 0 {
			return text[:i] + suffix
		}
		limit--
	}
	return text
}

func doneEnvelope(e TurnResult) string {
	body := strings.TrimSpace(e.Result)
	if body == "" {
		body = "(no text)"
	}
	return fmt.Sprintf("[wing] session %s finished (subtype=%s, turns=%d, %.1fs)\n\nLast message:\n%s\n\nInspect:   wing tail %s\nContinue:  wing run -r %s -p \"...\"",
		e.SessionID, e.Subtype, e.NumTurns, float64(e.DurationMS)/1000, truncate(body, 2000, "…"), e.SessionID, e.SessionID)
}

func askEnvelope(e Ask) string {
	var lines, headers []string
	for _, q := range e.Questions {
		header := strings.TrimSpace(q.Header)
		if q.Question != "" {
			key := header
			if q.Header == "" {
				key = strings.TrimSpace(q.ID)
			}
			if key != "" {
				headers = append(headers, key)
			}
		}
		text := strings.TrimSpace(q.Question)
		if text == "" {
			continue
		}
		if header != "" {
			text = "[" + header + "] " + text
		}
		var labels []string
		for _, option := range q.Options {
			if label := strings.TrimSpace(option.Label); label != "" {
				labels = append(labels, label)
			}
		}
		if len(labels) > 0 {
			text += "  (" + strings.Join(labels, " / ") + ")"
		}
		lines = append(lines, "- "+text)
	}
	if len(lines) == 0 {
		lines = append(lines, "- (no text)")
	}
	example := "<header>: <answer>  # 每题一行"
	if len(headers) == 1 {
		example = headers[0] + ": <answer>"
	}
	return fmt.Sprintf("[wing] session %s is waiting for your answer (tool_call_id=%s)\n\nQuestion:\n%s\n\nAnswer: wing run -r %s --tool-call-id %s -p \"%s\"",
		e.SessionID, e.ToolCallID, strings.Join(lines, "\n"), e.SessionID, e.ToolCallID, example)
}
