package tools

import (
	"fmt"
	"os"
	"path/filepath"
	"unicode/utf8"
)

// Truncate creates the model-facing text after full results have been emitted.
// maxLength is measured in Unicode characters. A negative value turns it off.
// tempDir is the gateway's $WING_HOME/core/tmp equivalent.
func Truncate(text, tempDir string, maxLength, keepChars int) string {
	if maxLength < 0 || len(text) <= maxLength {
		return text
	}
	count := utf8.RuneCountInString(text)
	if count <= maxLength {
		return text
	}
	keep := min(max(keepChars, 0), count/2)
	head, tail := truncateEdges(text, keep)
	note := "full result could not be saved to disk."
	if path := saveFullResult(text, tempDir); path != "" {
		note = fmt.Sprintf("full result saved to: %s. Use Read tool to view it.", path)
	}
	return fmt.Sprintf("%s\n... [truncated, original length: %d chars, %s]\n%s", head, count, note, tail)
}

func truncateEdges(text string, keep int) (string, string) {
	if keep == 0 {
		return "", ""
	}
	head, tail := 0, len(text)
	for range keep {
		_, first := utf8.DecodeRuneInString(text[head:])
		_, last := utf8.DecodeLastRuneInString(text[:tail])
		head += first
		tail -= last
	}
	return text[:head], text[tail:]
}

func saveFullResult(text, dir string) string {
	if dir == "" {
		return ""
	}
	dir, err := filepath.Abs(dir)
	if err != nil || os.MkdirAll(dir, 0o777) != nil {
		return ""
	}
	f, err := os.CreateTemp(dir, "wing_truncated_*.txt")
	if err != nil {
		return ""
	}
	_, writeErr := f.WriteString(text)
	closeErr := f.Close()
	if writeErr != nil || closeErr != nil {
		_ = os.Remove(f.Name())
		return ""
	}
	return f.Name()
}
