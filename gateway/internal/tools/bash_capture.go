package tools

import (
	"fmt"
	"log/slog"
	"strings"
	"sync"
	"unicode/utf8"
)

// BashCaptureLimits controls the per-stream character threshold and preview.
// A negative MaxLength selects the fallback limit used with truncation disabled.
type BashCaptureLimits struct {
	MaxLength, KeepChars int
}

const disabledCaptureLimit = 8 << 20

var warnDisabledCapture sync.Once

func bashCaptureLimits(limits *BashCaptureLimits) BashCaptureLimits {
	if limits == nil {
		return BashCaptureLimits{MaxLength: 100_000, KeepChars: 200}
	}
	value := *limits
	if value.MaxLength < 0 {
		warnDisabledCapture.Do(func() {
			slog.Warn("tool_result_truncate is disabled; Bash output is still capped", "chars", disabledCaptureLimit)
		})
		value.MaxLength = disabledCaptureLimit
	}
	value.KeepChars = max(value.KeepChars, 0)
	return value
}

type bashCapture struct {
	limits     BashCaptureLimits
	dir        string
	buffer     strings.Builder
	head, tail string
	spill      *spillFile
	chars      int
	partial    []byte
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
	previous := c.chars
	c.chars += utf8.RuneCountInString(text)
	if c.spill == nil {
		c.buffer.WriteString(text)
		if c.chars <= c.limits.MaxLength {
			return
		}
		c.spill = openSpill(c.dir)
		text = c.buffer.String()
		c.buffer.Reset()
		previous = 0
	}
	c.spill.write(text)
	keep := c.limits.KeepChars
	if need := keep - previous; need > 0 {
		head, _ := truncateEdges(text, min(need, c.chars-previous))
		c.head += strings.Clone(head)
	}
	if keep > 0 {
		if c.chars-previous < keep {
			text = c.tail + text
		}
		_, tail := truncateEdges(text, min(keep, c.chars))
		c.tail = strings.Clone(tail)
	}
}

func (c *bashCapture) text(cutShort bool) string {
	c.accept(decodeUTF8(c.partial))
	if c.spill == nil {
		return c.buffer.String()
	}
	c.spill.close()
	note := c.spill.note()
	if cutShort {
		note = fmt.Sprintf("stream cut off after %d chars; %s", c.chars, note)
	}
	keep := min(c.limits.KeepChars, c.chars/2)
	head, _ := truncateEdges(c.head, keep)
	_, tail := truncateEdges(c.tail, keep)
	return truncatedText(head, tail, c.chars, note)
}

func (c *bashCapture) discard() {
	if c.spill != nil {
		c.spill.discard()
	}
}
