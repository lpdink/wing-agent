package tools

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/process"
)

const confirmHeader = "Dangerous command"
const defaultBashTimeout = 120

func bash(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	args := struct {
		Command string `json:"command"`
		Timeout int64  `json:"timeout"`
	}{Timeout: defaultBashTimeout}
	if err := decodeArgs(raw, &args, "command"); err != nil {
		return Output{}, err
	}
	if !inv.Yolo && args.Command != "" {
		if err := confirmBash(ctx, inv, args.Command); err != nil {
			return Output{}, err
		}
	}
	budget := time.Duration(min(max(0, args.Timeout), math.MaxInt64/int64(time.Second))) * time.Second
	limits := bashCaptureLimits(inv.Truncation)
	var dir string
	if inv.Truncation != nil {
		dir = inv.Truncation.TempDir
	}
	out := bashCapture{limits: limits, dir: dir}
	errOut := bashCapture{limits: limits, dir: dir}
	result, err := process.Run(ctx, process.Command{
		Path: "/bin/sh", Args: []string{"-c", args.Command}, Dir: inv.CWD,
		Env: bashEnvironment(inv), Timeout: budget, Measure: inv.MeasureBash,
		Stdout: &out, Stderr: &errOut,
	})
	if ctx.Err() != nil {
		out.discard()
		errOut.discard()
		return Output{}, ctx.Err()
	}
	if err != nil && !errors.Is(err, process.ErrTimeout) {
		out.discard()
		errOut.discard()
		return Output{}, fail("[exit code: -1]\nError executing command: %v", err)
	}
	stdout, stderr := bashStreams(&out, &errOut, result.StdoutCut, result.StderrCut)
	output := Output{budgeted: true}
	elapsed := int(result.Elapsed / time.Second)
	if errors.Is(err, process.ErrTimeout) {
		text := fmt.Sprintf("[exit code: -1]\nError: Command timed out after %ds (budget %ds).\n"+
			"The process group was killed. Re-run with a larger `timeout` argument (seconds) if it needs longer, or narrow the command if it scans a large tree.", elapsed, args.Timeout)
		if stdout != "" {
			text += "\n\n--- partial stdout ---\n" + stdout
		}
		if stderr != "" {
			text += "\n\n--- partial stderr ---\n" + stderr
		}
		return output, ToolError(text)
	}
	text := fmt.Sprintf("[exit code: %d | %ds]", result.ExitCode, elapsed)
	if stdout != "" {
		text += "\n" + stdout
	}
	if stderr != "" {
		text += "\n[stderr] " + stderr
	}
	if result.ExitCode != 0 {
		return output, ToolError(text)
	}
	output.Content = text
	return output, nil
}

func bashEnvironment(inv Invocation) []string {
	env := make([]string, 0)
	for _, entry := range os.Environ() {
		key, _, _ := strings.Cut(entry, "=")
		switch key {
		case "WING_SESSION_ID", "WING_MODEL_ID", "WING_MODEL_NAME", "WING_WORKSPACE":
		default:
			env = append(env, entry)
		}
	}
	env = append(env, "WING_SESSION_ID="+inv.SessionID)
	if inv.ModelID != "" {
		env = append(env, "WING_MODEL_ID="+inv.ModelID)
	}
	if inv.Model != "" {
		env = append(env, "WING_MODEL_NAME="+inv.Model)
	}
	if inv.CWD != "" {
		env = append(env, "WING_WORKSPACE="+inv.CWD)
	}
	return env
}

// Directed replies also treat the four ASCII information separators as whitespace.
func feedbackSpace(r rune) bool { return unicode.IsSpace(r) || r >= 0x1c && r <= 0x1f }

func confirmBash(ctx context.Context, inv Invocation, command string) error {
	question := Question{ID: "dangerous_command", Header: confirmHeader,
		Question: "⚠️ Dangerous command detected:\n```bash\n" + command + "\n```\nProceed?",
		Options:  []Option{{"y", "Run this command once."}, {"n", "Reject it; nothing is executed."}, {"yolo", "Run it and skip this check for the session."}},
	}
	const rejected ToolError = "❌ Command rejected by user."
	for {
		feedback, err := requestFeedback(ctx, inv, []Question{question})
		if errors.Is(err, context.DeadlineExceeded) && ctx.Err() == nil {
			return fail("⚠️ Feedback timeout. The command was considered dangerous. Please try a different approach or ask user to respond in time.")
		}
		if err != nil {
			return err
		}
		if err := ctx.Err(); err != nil {
			return err
		}
		feedback = strings.TrimFunc(feedback, feedbackSpace)
		if feedback == AskCancelToken {
			return rejected
		}
		const prefix = confirmHeader + ": "
		var last string
		unanswered := true
		for _, line := range splitLines(feedback) {
			line = strings.TrimFunc(line, feedbackSpace)
			if line == "" {
				continue
			}
			last = line
			unanswered = unanswered && strings.TrimFunc(strings.TrimPrefix(line, prefix), feedbackSpace) == UnansweredAnswer
		}
		if last != "" && unanswered {
			return rejected
		}
		if answer, ok := strings.CutPrefix(last, prefix); ok {
			switch strings.ToLower(strings.TrimFunc(answer, feedbackSpace)) {
			case "y":
				return nil
			case "n":
				return rejected
			case "yolo":
				if inv.SetYolo != nil {
					inv.SetYolo(true)
				}
				return nil
			}
		}
		question.Question = "⚠️ Please choose one of the options."
	}
}

// decodeUTF8 replaces each malformed UTF-8 sequence with one replacement rune.
func decodeUTF8(raw []byte) string {
	if utf8.Valid(raw) {
		return string(raw)
	}
	var text strings.Builder
	for len(raw) > 0 {
		r, n := utf8.DecodeRune(raw)
		if r == utf8.RuneError && n == 1 && raw[0] >= 0xc2 && raw[0] <= 0xf4 {
			width := 2
			if raw[0] >= 0xe0 {
				width = 3
			}
			if raw[0] >= 0xf0 {
				width = 4
			}
			for n < min(width, len(raw)) && raw[n]&0xc0 == 0x80 {
				if n == 1 && (raw[0] == 0xe0 && raw[n] < 0xa0 || raw[0] == 0xed && raw[n] >= 0xa0 || raw[0] == 0xf0 && raw[n] < 0x90 || raw[0] == 0xf4 && raw[n] >= 0x90) {
					break
				}
				n++
			}
		}
		text.WriteRune(r)
		raw = raw[n:]
	}
	return text.String()
}
