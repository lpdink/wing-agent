package tools

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"strings"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/webfetch"
)

const webPageChars = 20000

func webFetch(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	args := struct {
		URL    string `json:"url"`
		Offset int    `json:"offset"`
		Limit  int    `json:"limit"`
	}{Limit: webPageChars}
	if err := decodeArgs(raw, &args, "url"); err != nil {
		return Output{}, err
	}
	if args.Offset < 0 || args.Limit < 1 || args.Limit > webPageChars {
		return Output{}, fail("WebFetch: expected offset >= 0 and limit between 1 and %d", webPageChars)
	}
	doc, err := webfetch.Fetch(ctx, args.URL)
	if err != nil {
		return Output{}, fail("WebFetch: %v", err)
	}
	if err := ctx.Err(); err != nil {
		return Output{}, err
	}
	return webPage(doc, args.Offset, args.Limit, inv.Truncation)
}

func webPage(doc webfetch.Document, offset, limit int, limits *Truncation) (Output, error) {
	text := doc.Markdown
	total := utf8.RuneCountInString(text)
	if offset >= total {
		return Output{}, fail("WebFetch: offset %d beyond document (%d characters)", offset, total)
	}
	// Budget the body before computing continuation. The source and spill
	// metadata stay visible even under a small result budget, as with Bash.
	if limits != nil && limits.MaxLength >= 0 {
		limit = min(limit, limits.MaxLength)
	}
	var header strings.Builder
	header.WriteString("[WebFetch ")
	// The TUI matches the leading status before any page text (ui/cells/tool_call.rs).
	if doc.StaticFallback {
		header.WriteString("static only: browser rendering unavailable | ")
	}
	header.WriteString(doc.URL)
	if doc.Title != "" {
		fmt.Fprintf(&header, " | %.240s", doc.Title)
	}
	if offset != 0 || total > limit {
		version := sha256.Sum256([]byte(text))
		fmt.Fprintf(&header, " | %d chars | version %x", total, version[:6])
		if offset == 0 && limits != nil && limits.TempDir != "" {
			spill := openSpill(limits.TempDir)
			spill.write(text)
			spill.close()
			fmt.Fprintf(&header, " | %s", spill.note())
		}
		text = text[runeOffset(text, offset):]
		if total-offset > limit {
			text = text[:runeOffset(text, limit)]
			if i := strings.LastIndex(text, "\n\n"); i >= len(text)*3/4 {
				text = text[:i+2]
			}
			if limit > 0 {
				fmt.Fprintf(&header, " | next offset %d", offset+utf8.RuneCountInString(text))
			} else {
				header.WriteString(" | body omitted: max_length=0")
			}
		}
		fmt.Fprintf(&header, " | offset %d", offset)
	}
	header.WriteString("]\n")
	header.WriteString(text)
	return Output{Content: header.String(), budgeted: true}, nil
}

func runeOffset(text string, n int) int {
	for i := range text {
		if n == 0 {
			return i
		}
		n--
	}
	return len(text)
}
