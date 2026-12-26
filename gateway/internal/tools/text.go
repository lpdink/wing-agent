package tools

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"mime"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"unicode/utf8"
)

const maxReadLines = 2000

func readFile(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	args := struct {
		Path        string `json:"path"`
		Offset      int    `json:"offset"`
		Limit       int    `json:"limit"`
		LineNumbers bool   `json:"line_numbers"`
	}{Offset: 1, Limit: maxReadLines}
	if err := decodeArgs(raw, &args, "path"); err != nil {
		return Output{}, err
	}
	path := resolvePath(inv.CWD, args.Path)
	if strings.ContainsRune(path, 0) {
		return Output{}, errors.New("embedded null character in path")
	}
	info, err := os.Stat(path)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) || errors.Is(err, fs.ErrPermission) {
			return Output{}, fail("read_file: %s: %s", path, fileReason(err))
		}
		return Output{}, err
	}
	if info.IsDir() {
		return Output{}, fail("read_file: %s: Is a directory", path)
	}
	data, err := readBytes(ctx, path, -1)
	if err != nil {
		var pathErr *os.PathError
		var errno syscall.Errno
		if errors.As(err, &pathErr) && pathErr.Op == "open" && errors.As(pathErr.Err, &errno) {
			reason := errno.Error()
			reason = strings.ToUpper(reason[:1]) + reason[1:]
			return Output{}, fail("read_file: %s: [Errno %d] %s: %s", path, int(errno), reason, displayRepr(pathErr.Path))
		}
		return Output{}, fail("read_file: %s: %v", path, err)
	}
	if bytes.IndexByte(data[:min(len(data), 8192)], 0) >= 0 {
		kind := binaryMIME(path)
		hint := ""
		if isImageMIME(kind) || (inv.Images.Inspect != nil && inv.Images.Inspect(data[:min(len(data), 64)]).MIME != "") {
			hint = " — use ReadImage to view images"
		}
		return Output{}, fail("read_file: %s: Binary file (%s)%s", path, kind, hint)
	}
	text, encoding := string(data), "utf-8"
	if utf8.Valid(data) {
		text = strings.TrimPrefix(text, "\ufeff")
	} else {
		encoding = "latin-1"
		var decoded strings.Builder
		for _, b := range data {
			decoded.WriteRune(rune(b))
		}
		text = decoded.String()
	}
	lines := splitLines(text)
	total := len(lines)
	if total == 0 {
		return Output{Content: fmt.Sprintf("[file: %s | empty | %s]", path, encoding)}, nil
	}
	start := 0
	switch {
	case args.Offset < 0:
		start = max(0, total+args.Offset)
	case args.Offset > 0:
		start = min(args.Offset-1, total)
	}
	mtime := info.ModTime().Unix()
	if start >= total {
		return Output{Content: fmt.Sprintf("[file: %s | offset %d beyond EOF (%d lines) | %s | mtime %d]", path, args.Offset, total, encoding, mtime)}, nil
	}
	end := min(start+max(1, min(args.Limit, maxReadLines)), total)
	selected := lines[start:end]
	if args.LineNumbers {
		for i, line := range selected {
			selected[i] = fmt.Sprintf("%d→%s", start+i+1, line)
		}
	}
	result := fmt.Sprintf("[file: %s | lines %d-%d/%d | %s | mtime %d]\n%s", path, start+1, end, total, encoding, mtime, strings.Join(selected, "\n"))
	if end < total {
		result += fmt.Sprintf("\n[... %d more lines]", total-end)
	}
	return Output{Content: result}, nil
}

func binaryMIME(path string) string {
	ext := strings.ToLower(filepath.Ext(path))
	if ext == ".bin" {
		return "application/octet-stream"
	}
	if kind := mime.TypeByExtension(ext); kind != "" {
		kind, _, _ = mime.ParseMediaType(kind)
		return kind
	}
	return "unknown"
}

func (s *builtinState) write(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	var args struct {
		Path    string `json:"path"`
		Content string `json:"content"`
	}
	if err := decodeArgs(raw, &args, "path", "content"); err != nil {
		return Output{}, err
	}
	path := resolvePath(inv.CWD, args.Path)
	if strings.ContainsRune(path, 0) {
		return Output{}, fail("write: error writing '%s': embedded null character in path", path)
	}
	diff, result, err := s.writeFile(ctx, inv, path, args.Content)
	if err != nil {
		reason := fileReason(err)
		if errors.Is(err, fs.ErrNotExist) {
			reason = "No such file or directory"
		}
		return Output{}, fail("write: cannot write '%s': %s", path, reason)
	}
	if inv.EmitDiff != nil {
		inv.EmitDiff(diff)
	}
	return Output{Content: result}, nil
}

func (s *builtinState) writeFile(ctx context.Context, inv Invocation, path, content string) (Diff, string, error) {
	release, err := s.lockFiles(ctx)
	if err != nil {
		return Diff{}, "", err
	}
	defer func() { release() }()
	target, linked, err := writePath(path)
	if err != nil {
		return Diff{}, "", err
	}
	target = resolvedWriteParent(target)
	info, err := os.Stat(target)
	if err != nil && !errors.Is(err, fs.ErrNotExist) {
		return Diff{}, "", err
	}
	if info != nil && !info.IsDir() && !info.Mode().IsRegular() {
		release()
		release = func() {}
	}
	var old *string
	oldLines := 0
	if info != nil && info.Mode().IsRegular() {
		if text, err := readText(ctx, target); err == nil {
			old = &text
			oldLines = len(splitLines(text))
		}
	}
	if err := replaceText(ctx, target, content, info, linked); err != nil {
		return Diff{}, "", err
	}
	diff := Diff{SessionID: inv.SessionID, CallID: inv.CallID, Path: path, OldText: old, NewText: content, OldStartLine: 1, NewStartLine: 1}
	newLines := len(splitLines(content))
	if info != nil {
		return diff, fmt.Sprintf("write: ok (overwritten)\n  %d → %d lines, %d bytes", oldLines, newLines, len(content)), nil
	}
	return diff, fmt.Sprintf("write: ok (created)\n  %d lines, %d bytes", newLines, len(content)), nil
}

func (s *builtinState) edit(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	var args struct {
		Path       string `json:"path"`
		Old        string `json:"old_string"`
		New        string `json:"new_string"`
		ReplaceAll bool   `json:"replace_all"`
	}
	if err := decodeArgs(raw, &args, "path", "old_string", "new_string"); err != nil {
		return Output{}, err
	}
	path := resolvePath(inv.CWD, args.Path)
	if strings.ContainsRune(path, 0) {
		return Output{}, errors.New("embedded null character in path")
	}
	edit, err := s.editFile(ctx, path, args.Old, args.New, args.ReplaceAll)
	if err != nil {
		return Output{}, err
	}
	if inv.EmitDiff != nil {
		oldLines, newLines := diffLines(edit.old), diffLines(edit.new)
		for i, pos := range edit.positions {
			oldText, oldStart := oldLines.window(pos, len(args.Old))
			newText, newStart := newLines.window(pos+i*(len(args.New)-len(args.Old)), len(args.New))
			inv.EmitDiff(Diff{SessionID: inv.SessionID, CallID: inv.CallID, Path: path, OldText: &oldText, NewText: newText, OldStartLine: oldStart, NewStartLine: newStart})
		}
	}
	stats := fmt.Sprintf("  file: %d → %d lines", len(splitLines(edit.old)), len(splitLines(edit.new)))
	if args.ReplaceAll {
		return Output{Content: fmt.Sprintf("edit: ok (%d replacements)\n%s", len(edit.positions), stats)}, nil
	}
	line := strings.Count(edit.old[:edit.positions[0]], "\n") + 1
	return Output{Content: fmt.Sprintf("edit: ok @ line %d\n  replaced: %d → %d lines\n%s", line, len(splitLines(args.Old)), len(splitLines(args.New)), stats)}, nil
}

type editResult struct {
	old, new  string
	positions []int
}

func (s *builtinState) editFile(ctx context.Context, path, old, replacement string, all bool) (editResult, error) {
	release, err := s.lockFiles(ctx)
	if err != nil {
		return editResult{}, err
	}
	defer func() { release() }()
	target, linked, targetErr := writePath(path)
	if targetErr != nil {
		if errors.Is(targetErr, fs.ErrNotExist) || errors.Is(targetErr, fs.ErrPermission) {
			return editResult{}, fail("edit: %s: %s", path, fileReason(targetErr))
		}
		return editResult{}, targetErr
	}
	target = resolvedWriteParent(target)
	info, statErr := os.Stat(target)
	if statErr == nil && !info.IsDir() && !info.Mode().IsRegular() {
		release()
		release = func() {}
	}
	text, err := readText(ctx, target)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) || errors.Is(err, fs.ErrPermission) || errors.Is(err, syscall.EISDIR) {
			return editResult{}, fail("edit: %s: %s", path, fileReason(err))
		}
		return editResult{}, err
	}
	if old == "" {
		return editResult{}, fail("edit: old_string cannot be empty")
	}
	count := strings.Count(text, old)
	if count == 0 {
		lines := splitLines(text)
		if len(lines) == 0 {
			return editResult{}, fail("edit: old_string not found (file is empty)")
		}
		return editResult{}, fail("edit: old_string not found in %d lines\nfile starts with:\n%s", len(lines), strings.Join(lines[:min(3, len(lines))], "\n"))
	}
	if count > 1 && !all {
		lines := make([]string, 0, 5)
		for start := 0; len(lines) < 5; {
			match := strings.Index(text[start:], old)
			if match < 0 {
				break
			}
			pos := start + match
			lines = append(lines, strconv.Itoa(strings.Count(text[:pos], "\n")+1))
			start = pos + 1 // Include overlapping occurrences in the diagnostic.
		}
		return editResult{}, fail("edit: ambiguous (%d matches) at lines: %s — use replace_all=True", count, strings.Join(lines, ", "))
	}
	positions := make([]int, 0, count)
	for start := 0; len(positions) < count; {
		pos := start + strings.Index(text[start:], old)
		positions = append(positions, pos)
		start = pos + len(old)
	}
	newText := strings.ReplaceAll(text, old, replacement)
	if statErr != nil && !errors.Is(statErr, fs.ErrNotExist) {
		return editResult{}, fail("edit: write failed: %s", fileReason(statErr))
	}
	if err := replaceText(ctx, target, newText, info, linked); err != nil {
		return editResult{}, fail("edit: write failed: %s", fileReason(err))
	}
	return editResult{text, newText, positions}, nil
}

// diffLines records line offsets once so even replace_all diff windows can be
// extracted without repeatedly scanning the complete file.
type diffIndex struct {
	lines    []string
	newlines []int
}

func diffLines(text string) diffIndex {
	var d diffIndex
	start := 0
	for i := range len(text) {
		if text[i] != '\n' {
			continue
		}
		d.lines = append(d.lines, strings.TrimSuffix(text[start:i], "\r"))
		d.newlines = append(d.newlines, i)
		start = i + 1
	}
	if start < len(text) {
		d.lines = append(d.lines, strings.TrimSuffix(text[start:], "\r"))
	}
	return d
}

func (d diffIndex) window(start, length int) (string, int) {
	first := sort.SearchInts(d.newlines, start)
	last := sort.SearchInts(d.newlines, start+max(0, length-1))
	lo, hi := max(0, first-3), min(len(d.lines), last+4)
	return strings.Join(d.lines[lo:hi], "\n"), lo + 1
}
