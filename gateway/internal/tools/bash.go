package tools

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"regexp"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/process"
)

const confirmHeader = "Dangerous command"

func bash(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	args := struct {
		Command string `json:"command"`
		Timeout int64  `json:"timeout"`
	}{Timeout: 30}
	if err := decodeArgs(raw, &args, "command"); err != nil {
		return Output{}, err
	}
	if !inv.Yolo && !safeCommand(args.Command, inv.SafeCommandPatterns) {
		if err := confirmBash(ctx, inv, args.Command); err != nil {
			return Output{}, err
		}
	}
	budget := time.Duration(min(max(0, args.Timeout), math.MaxInt64/int64(time.Second))) * time.Second
	result, err := process.Run(ctx, process.Command{
		Path: "/bin/sh", Args: []string{"-c", args.Command}, Dir: inv.CWD,
		Env: append(os.Environ(), "WING_SESSION_ID="+inv.SessionID), Timeout: budget, Measure: inv.MeasureBash,
	})
	if ctx.Err() != nil {
		return Output{}, ctx.Err()
	}
	stdout, stderr := decodeUTF8(result.Stdout), decodeUTF8(result.Stderr)
	elapsed := int(result.Elapsed / time.Second)
	if errors.Is(err, process.ErrTimeout) {
		text := fmt.Sprintf("[exit code: -1]\nError: Command timed out after %ds", elapsed)
		if stdout != "" {
			text += "\n\n--- partial stdout ---\n" + stdout
		}
		if stderr != "" {
			text += "\n\n--- partial stderr ---\n" + stderr
		}
		return Output{}, ToolError(text)
	}
	if err != nil {
		return Output{}, fail("[exit code: -1]\nError executing command: %v", err)
	}
	text := fmt.Sprintf("[exit code: %d | %ds]", result.ExitCode, elapsed)
	if stdout != "" {
		text += "\n" + stdout
	}
	if stderr != "" {
		text += "\n[stderr] " + stderr
	}
	if result.ExitCode != 0 {
		return Output{}, ToolError(text)
	}
	return Output{Content: text}, nil
}

func safeCommand(command string, patterns []string) bool {
	command = strings.TrimSpace(command)
	if command == "" {
		return true
	}
	for _, pattern := range patterns {
		// Go's shorthand classes and word boundaries are ASCII. Keep commands
		// containing non-ASCII text on the confirmation path for those patterns.
		if !isASCII(command) && strings.ContainsAny(pattern, `\`) {
			continue
		}
		// RE2's \z and \p escapes have no Python re equivalent.
		if strings.Contains(pattern, `\z`) || strings.Contains(pattern, `\p`) || strings.Contains(pattern, `\P`) || strings.Contains(pattern, `\C`) || strings.Contains(pattern, `\Q`) {
			continue
		}
		re, err := regexp.Compile(pattern)
		if err == nil && re.MatchString(command) {
			return true
		}
	}
	return false
}

func isASCII(s string) bool {
	for i := 0; i < len(s); i++ {
		if s[i] >= utf8.RuneSelf {
			return false
		}
	}
	return true
}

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
		feedback = strings.TrimSpace(feedback)
		if feedback == AskCancelToken || feedback == "" {
			return rejected
		}
		const prefix = confirmHeader + ": "
		var last string
		unanswered := true
		for _, line := range splitLines(feedback) {
			line = strings.TrimSpace(line)
			if line == "" {
				continue
			}
			last = line
			unanswered = unanswered && strings.TrimSpace(strings.TrimPrefix(line, prefix)) == UnansweredAnswer
		}
		if unanswered {
			return rejected
		}
		if answer, ok := strings.CutPrefix(last, prefix); ok {
			switch strings.ToLower(strings.TrimSpace(answer)) {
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
