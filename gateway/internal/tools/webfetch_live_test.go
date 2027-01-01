package tools

import (
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/webfetch"
)

var destinations = regexp.MustCompile(`\]\([^)]*\)`)

var liveDir = flag.String("webfetch-live", "", "write public WebFetch samples to this private directory (network required)")

// External pages change. Report individual failures for manual comparison with
// a fresh browser from the same network, outside the deterministic CI suite.
func TestLivePages(t *testing.T) {
	if *liveDir == "" {
		t.Skip("requires -webfetch-live")
	}
	data, err := os.ReadFile("../../../docs/webfetch-sample.tsv")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(*liveDir, 0700); err != nil {
		t.Fatal(err)
	}
	for i, line := range strings.Split(strings.TrimSpace(string(data)), "\n") {
		raw, anchors, _ := strings.Cut(line, "\t")
		id := fmt.Sprintf("%02d", i+1)
		t.Run(id, func(t *testing.T) {
			t.Parallel()
			start := time.Now()
			doc, err := webfetch.Fetch(t.Context(), raw)
			duration := time.Since(start).Milliseconds()
			if err != nil {
				t.Logf("%s %dms %s failed: %v", id, duration, raw, err)
				return
			}
			if err := os.WriteFile(filepath.Join(*liveDir, id+".md"), []byte(doc.Markdown), 0600); err != nil {
				t.Fatal(err)
			}
			first, err := webPage(doc, 0, webPageChars, nil)
			if err != nil {
				t.Fatal(err)
			}
			_, preview, _ := strings.Cut(first.Content, "\n")
			t.Logf("%s %dms %s rendered=%t chars=%d first=%d missing=%q first_missing=%q", id, duration, raw, doc.Rendered, utf8.RuneCountInString(doc.Markdown), utf8.RuneCountInString(preview), missingTerms(doc.Markdown, anchors), missingTerms(preview, anchors))
		})
	}
}

func missingTerms(markdown, anchors string) []string {
	if anchors == "-" {
		return nil
	}
	var missing []string
	text := destinations.ReplaceAllString(markdown, "]")
	text = strings.Join(strings.Fields(strings.NewReplacer("[", "", "]", "", "`", "", "*", "").Replace(strings.ToLower(text))), " ")
	for _, a := range strings.Split(anchors, "|") {
		if !strings.Contains(text, strings.ToLower(a)) {
			missing = append(missing, a)
		}
	}
	return missing
}
