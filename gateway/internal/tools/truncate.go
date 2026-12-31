package tools

import (
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"unicode/utf8"
)

const (
	spillCapBytes = 64 << 20
	markerPrefix  = "... [truncated, original length: "
)

// ModelText bounds the model-facing copy. Only a tool that already budgeted its
// streams can preserve its diagnostic envelope without a second truncation.
// A negative character limit disables result truncation.
func (out Output) ModelText(tempDir string, maxLength, keepChars int) string {
	text := out.Content
	if out.budgeted || maxLength < 0 || len(text) <= maxLength {
		return text
	}
	count := utf8.RuneCountInString(text)
	if count <= maxLength {
		return text
	}
	keep := min(max(keepChars, 0), maxLength/2)
	head, tail := truncateEdges(text, keep)
	spill := openSpill(tempDir)
	spill.write(text)
	spill.close()
	return truncatedText(head, tail, count, spill.note())
}

func truncatedText(head, tail string, count int, note string) string {
	return fmt.Sprintf("%s\n%s%d chars, %s]\n%s", head, markerPrefix, count, note, tail)
}

func truncateEdges(text string, keep int) (string, string) {
	head, tail := 0, len(text)
	for range keep {
		_, first := utf8.DecodeRuneInString(text[head:])
		_, last := utf8.DecodeLastRuneInString(text[:tail])
		head += first
		tail -= last
	}
	return text[:head], text[tail:]
}

type spillFile struct {
	file      *os.File
	path      string
	remaining int
	capped    bool
}

func openSpill(dir string) *spillFile {
	spill := &spillFile{remaining: spillCapBytes}
	if dir == "" {
		return spill
	}
	dir, err := filepath.Abs(dir)
	if err == nil {
		err = os.MkdirAll(dir, 0o700)
	}
	if err == nil {
		spill.file, err = os.CreateTemp(dir, "wing_truncated_*.txt")
		if err == nil {
			spill.path = spill.file.Name()
		}
	}
	if err != nil {
		slog.Warn("failed to open tool result spill file", "error", err)
	}
	return spill
}

func (s *spillFile) write(text string) {
	if s.file == nil || s.capped {
		return
	}
	if len(text) > s.remaining {
		end := s.remaining
		for end > 0 && !utf8.RuneStart(text[end]) {
			end--
		}
		text = text[:end]
		s.capped = true
	}
	if n, err := s.file.WriteString(text); err != nil {
		slog.Warn("failed to write tool result spill file", "error", err)
		s.discard()
	} else {
		s.remaining -= n
	}
}

func (s *spillFile) close() {
	if s.file == nil {
		return
	}
	err := s.file.Close()
	s.file = nil
	if err != nil {
		slog.Warn("failed to close tool result spill file", "error", err)
		s.discard()
	}
}

func (s *spillFile) discard() {
	if s.file != nil {
		_ = s.file.Close()
		s.file = nil
	}
	if s.path != "" {
		if err := os.Remove(s.path); err != nil && !os.IsNotExist(err) {
			slog.Warn("failed to remove tool result spill file", "error", err)
		}
		s.path = ""
	}
}

func (s *spillFile) note() string {
	if s.path == "" {
		return "full result could not be saved to disk."
	}
	if s.capped {
		return fmt.Sprintf("full result saved to: %s but capped at the %d bytes spill cap. Use Read tool to view it.", s.path, spillCapBytes)
	}
	return "full result saved to: " + s.path + ". Use Read tool to view it."
}
