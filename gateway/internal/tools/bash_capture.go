package tools

import (
	"fmt"
	"log/slog"
	"slices"
	"strings"
	"sync"
	"unicode/utf8"
)

// BashCaptureLimits sets the shared command budget and per-edge preview limit.
// A negative MaxLength selects the fallback limit used with truncation disabled.
type BashCaptureLimits struct {
	MaxLength, KeepChars int
}

const bashOutputBudget = 24_000
const disabledCaptureLimit = 8 << 20

var warnDisabledCapture sync.Once

func bashCaptureLimits(limits *BashCaptureLimits) BashCaptureLimits {
	if limits == nil || limits.MaxLength >= bashOutputBudget {
		return BashCaptureLimits{MaxLength: bashOutputBudget, KeepChars: bashOutputBudget / 2}
	}
	value := *limits
	if value.MaxLength < 0 {
		warnDisabledCapture.Do(func() {
			slog.Warn("tool_result_truncate is disabled; Bash output is still capped", "chars", disabledCaptureLimit)
		})
		value.MaxLength = disabledCaptureLimit
	}
	value.KeepChars = min(max(value.KeepChars, 0), value.MaxLength/2)
	return value
}

type bashCapture struct {
	limits  BashCaptureLimits
	dir     string
	buffer  strings.Builder
	head    string
	tail    []rune
	next    int
	spill   *spillFile
	chars   int
	partial []byte
}

func (c *bashCapture) Write(p []byte) (int, error) {
	data := p
	if len(c.partial) > 0 {
		data = append(c.partial, p...)
		c.partial = nil
	}
	end := len(data)
	// A partial UTF-8 sequence can only begin in the last three bytes.
	for i := end - 1; i >= max(0, end-3); i-- {
		if utf8.RuneStart(data[i]) {
			if !utf8.FullRune(data[i:]) {
				c.partial = append(c.partial, data[i:]...)
				end = i
			}
			break
		}
	}
	c.accept(decodeUTF8(data[:end]))
	return len(p), nil
}

func (c *bashCapture) accept(text string) {
	c.chars += utf8.RuneCountInString(text)
	if c.spill == nil {
		c.buffer.WriteString(text)
		if c.chars > c.limits.MaxLength {
			c.startSpill()
		}
		return
	}
	c.appendSpill(text)
}

func (c *bashCapture) startSpill() {
	text := c.buffer.String()
	c.buffer.Reset()
	c.spill = openSpill(c.dir)
	// One extra character on each side distinguishes a complete line from a partial one.
	width := min(c.chars, c.limits.KeepChars+1)
	c.tail = make([]rune, width)
	head, _ := truncateEdges(text, width)
	c.head = strings.Clone(head)
	c.appendSpill(text)
}

func (c *bashCapture) appendSpill(text string) {
	c.spill.write(text)
	// A ring keeps memory bounded even for millions of single-character writes.
	for _, r := range text {
		c.tail[c.next] = r
		c.next++
		if c.next == len(c.tail) {
			c.next = 0
		}
	}
}

// Share the output budget, lending unused capacity to the longer stream.
func bashStreams(out, errOut *bashCapture, stdoutCut, stderrCut bool) (string, string) {
	out.accept(decodeUTF8(out.partial))
	errOut.accept(decodeUTF8(errOut.partial))
	budget := out.limits.MaxLength
	stdoutBudget, stderrBudget := budget, budget
	if budget != disabledCaptureLimit {
		stdoutBudget -= min(errOut.chars, budget/2)
		stderrBudget -= min(out.chars, stdoutBudget)
	}
	return out.text(stdoutBudget, stdoutCut), errOut.text(stderrBudget, stderrCut)
}

func (c *bashCapture) text(budget int, cutShort bool) string {
	if c.spill == nil {
		if c.chars <= budget {
			return c.buffer.String()
		}
		// The other stream consumed part of the budget after this stream was buffered.
		c.startSpill()
	}
	c.spill.close()
	note := c.spill.note()
	if cutShort {
		note = fmt.Sprintf("stream cut off after %d chars; %s", c.chars, note)
	}
	keep := min(c.limits.KeepChars, budget/2)
	head, _ := truncateEdges(c.head, keep)
	suffix := slices.Concat(c.tail[c.next:], c.tail[:c.next])
	start := len(suffix) - keep
	tail := string(suffix[start:])
	// Avoid cutting lines unless that would discard more than half the preview.
	if c.head[len(head)] != '\n' {
		if i := strings.LastIndexByte(head, '\n'); i >= 0 && utf8.RuneCountInString(head[:i]) >= keep/2 {
			head = head[:i]
		}
	}
	if suffix[start-1] != '\n' {
		if i := strings.IndexByte(tail, '\n'); i >= 0 && utf8.RuneCountInString(tail[i+1:]) >= keep/2 {
			tail = tail[i+1:]
		}
	}
	return truncatedText(head, tail, c.chars, note)
}

func (c *bashCapture) discard() {
	if c.spill != nil {
		c.spill.discard()
	}
}
