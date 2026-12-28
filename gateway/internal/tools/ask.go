package tools

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"time"
)

const (
	FeedbackTimeout  = 6000 * time.Second
	AskCancelToken   = "__wing_ask_cancelled__"
	UnansweredAnswer = "(user did not answer)"
)

func askUser(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	var args struct {
		Questions []any `json:"questions"`
	}
	if err := decodeArgs(raw, &args, "questions"); err != nil {
		return Output{}, err
	}
	if len(args.Questions) == 0 {
		return Output{}, fail("At least one question is required.")
	}
	if len(args.Questions) > 4 {
		return Output{}, fail("Too many questions: %d (at most 4).", len(args.Questions))
	}
	questions := make([]Question, 0, len(args.Questions))
	seen := map[string]bool{}
	for i, item := range args.Questions {
		q, err := normalizeQuestion(item, i)
		if err != nil {
			return Output{}, err
		}
		if seen[q.ID] {
			return Output{}, fail("Duplicate question id: '%s'. Each question must have a unique id.", q.ID)
		}
		seen[q.ID] = true
		questions = append(questions, q)
	}
	feedback, err := requestFeedback(ctx, inv, questions)
	if errors.Is(err, context.DeadlineExceeded) && ctx.Err() == nil {
		return Output{}, fail("⚠️ Feedback timeout. User did not respond in time. Please proceed with your best judgment or try again.")
	}
	if err != nil {
		return Output{}, err
	}
	if strings.TrimSpace(feedback) == AskCancelToken {
		return Output{Content: "User cancelled the questions. Proceed with your best judgment."}, nil
	}
	lines := splitLines(strings.TrimSpace(feedback))
	for i, line := range lines {
		lines[i] = strings.TrimPrefix(line, questions[min(i, len(questions)-1)].Header+": ")
	}
	answer := strings.TrimSpace(strings.Join(lines, "\n"))
	if answer == "" {
		answer = "(user gave no answer)"
	}
	return Output{Content: answer}, nil
}

func requestFeedback(ctx context.Context, inv Invocation, questions []Question) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if inv.Ask == nil {
		return "", fail("No feedback port is available for this session.")
	}
	return inv.Ask.Ask(ctx, inv.CallID, questions, FeedbackTimeout)
}

func normalizeQuestion(item any, i int) (Question, error) {
	raw, ok := item.(map[string]any)
	if !ok {
		return Question{}, fail("Question #%d is malformed: %s", i+1, displayRepr(item))
	}
	id := strconv.Itoa(i + 1)
	if truthy(raw["id"]) {
		id = cleanText(raw["id"])
	} else {
		id = "q" + id
	}
	q := Question{ID: id, Header: cleanText(raw["header"]), Question: cleanText(raw["question"]), MultiSelect: truthy(raw["multiSelect"]) || truthy(raw["multi_select"]), Options: []Option{}}
	if q.Question == "" {
		return Question{}, fail("Question '%s' has empty question text.", id)
	}
	if q.Header == "" {
		q.Header = id
	}
	var options []any
	if truthy(raw["options"]) {
		var ok bool
		options, ok = raw["options"].([]any)
		if !ok {
			return Question{}, fail("Question '%s' has malformed options: %s", id, displayRepr(raw["options"]))
		}
	}
	for _, rawOption := range options {
		var option Option
		switch v := rawOption.(type) {
		case string:
			option.Label = strings.TrimSpace(v)
		case map[string]any:
			option = Option{cleanText(v["label"]), cleanText(v["description"])}
		default:
			return Question{}, fail("Question '%s' has a malformed option: %s", id, displayRepr(v))
		}
		if option.Label == "" {
			return Question{}, fail("Question '%s' has an option with an empty label.", id)
		}
		q.Options = append(q.Options, option)
	}
	if len(q.Options) > 4 {
		return Question{}, fail("Question '%s' has %d options; at most 4 are allowed.", id, len(q.Options))
	}
	labels := make(map[string]bool, len(q.Options))
	for _, option := range q.Options {
		if labels[option.Label] {
			return Question{}, fail("Question '%s' has duplicate option labels.", id)
		}
		labels[option.Label] = true
	}
	return q, nil
}

func truthy(v any) bool {
	switch v := v.(type) {
	case nil:
		return false
	case bool:
		return v
	case string:
		return v != ""
	case json.Number:
		mantissa, _, _ := strings.Cut(strings.ToLower(v.String()), "e")
		return strings.ContainsAny(mantissa, "123456789")
	case []any:
		return len(v) > 0
	case map[string]any:
		return len(v) > 0
	default:
		return true
	}
}

func cleanText(v any) string {
	if !truthy(v) {
		return ""
	}
	if text, ok := v.(string); ok {
		return strings.TrimSpace(text)
	}
	return strings.TrimSpace(displayRepr(v))
}

func displayRepr(v any) string {
	switch v := v.(type) {
	case nil:
		return "None"
	case bool:
		if v {
			return "True"
		}
		return "False"
	case string:
		if strings.Contains(v, "'") && !strings.Contains(v, `"`) {
			return strconv.Quote(v)
		}
		quoted := strconv.Quote(v)
		body := strings.ReplaceAll(quoted[1:len(quoted)-1], `\"`, `"`)
		return "'" + strings.ReplaceAll(body, "'", `\'`) + "'"
	case []any:
		items := make([]string, len(v))
		for i, item := range v {
			items[i] = displayRepr(item)
		}
		return "[" + strings.Join(items, ", ") + "]"
	default:
		return fmt.Sprint(v)
	}
}

// Directed answers may use Unicode line separators, CRLF or ASCII record separators.
func splitLines(text string) []string {
	var lines []string
	start := 0
	for i, ch := range text {
		if i < start {
			continue
		}
		switch ch {
		case '\n', '\r', '\v', '\f', '\x1c', '\x1d', '\x1e', '\u0085', '\u2028', '\u2029':
			lines = append(lines, text[start:i])
			start = i + len(string(ch))
			if ch == '\r' && start < len(text) && text[start] == '\n' {
				start++
			}
		}
	}
	if start < len(text) {
		lines = append(lines, text[start:])
	}
	return lines
}
