package tools

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"strings"
	"syscall"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/media"
)

const (
	maxReadLines = 2000
	maxReadBytes = 64 << 20
	maxLineChars = 1 << 20
)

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
	preflight, err := os.Stat(path)
	if err != nil {
		return Output{}, fail("read_file: %s: %s", path, fileReason(err))
	}
	if err := checkReadMode(path, preflight.Mode()); err != nil {
		return Output{}, err
	}
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NONBLOCK, 0)
	if err != nil {
		var errno syscall.Errno
		if errors.As(err, &errno) {
			reason := errno.Error()
			return Output{}, fail("read_file: %s: [Errno %d] %s: %s", path, errno, strings.ToUpper(reason[:1])+reason[1:], displayRepr(path))
		}
		return Output{}, fail("read_file: %s: %v", path, err)
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		return Output{}, fail("read_file: %s: %v", path, err)
	}
	if err := checkReadMode(path, info.Mode()); err != nil {
		return Output{}, err
	}
	var probe [8192]byte
	n, err := io.ReadFull(file, probe[:])
	if err != nil && !errors.Is(err, io.EOF) && !errors.Is(err, io.ErrUnexpectedEOF) {
		return Output{}, fail("read_file: %s: %v", path, err)
	}
	if bytes.IndexByte(probe[:n], 0) >= 0 {
		kind := binaryMIME(path)
		hint := ""
		if isImageMIME(kind) || media.SniffImageMIME(probe[:n]) != "" {
			hint = " — use ReadImage to view images"
		}
		return Output{}, fail("read_file: %s: Binary file (%s)%s", path, kind, hint)
	}
	if info.Size() > maxReadBytes {
		return Output{}, readTooLarge(path, info.Size())
	}

	start := max(args.Offset, 1) - 1
	limit := min(max(args.Limit, 1), maxReadLines)
	if args.Offset < 0 {
		total, _, _, err := scanReadFile(ctx, file, 0, 0)
		if err != nil {
			return Output{}, err
		}
		start = max(total+args.Offset, 0)
	}
	total, encoding, lines, err := scanReadFile(ctx, file, start, limit)
	if err != nil {
		return Output{}, err
	}
	if total == 0 {
		return Output{Content: fmt.Sprintf("[file: %s | empty | %s]", path, encoding)}, nil
	}
	mtime := info.ModTime().Unix()
	if start >= total {
		return Output{Content: fmt.Sprintf("[file: %s | offset %d beyond EOF (%d lines) | %s | mtime %d]", path, args.Offset, total, encoding, mtime)}, nil
	}
	var result strings.Builder
	end := start + len(lines)
	fmt.Fprintf(&result, "[file: %s | lines %d-%d/%d | %s | mtime %d]", path, start+1, end, total, encoding, mtime)
	for i, line := range lines {
		result.WriteByte('\n')
		if args.LineNumbers {
			fmt.Fprintf(&result, "%d→", start+i+1)
		}
		result.WriteString(line)
	}
	if end < total {
		fmt.Fprintf(&result, "\n[... %d more lines]", total-end)
	}
	return Output{Content: result.String()}, nil
}

func checkReadMode(path string, mode fs.FileMode) error {
	if mode.IsDir() {
		return fail("read_file: %s: Is a directory", path)
	}
	if !mode.IsRegular() {
		return fail("read_file: %s: Not a regular file", path)
	}
	return nil
}

func readTooLarge(path string, size int64) error {
	quoted := shellQuote(path)
	return fail("read_file: %s: %s exceeds the %s read gate (MAX_READ_BYTES).\nRead a slice instead, e.g.: sed -n '1,20p' %s\nor grep it: Grep with pattern=... path=%s",
		path, media.FormatSize(size), media.FormatSize(maxReadBytes), quoted, quoted)
}

var errReadEncoding = errors.New("invalid UTF-8")

func scanReadFile(ctx context.Context, file *os.File, start, limit int) (int, string, []string, error) {
	total, lines, err := scanReadPass(ctx, file, start, limit, false)
	encoding := "utf-8"
	if errors.Is(err, errReadEncoding) {
		encoding = "latin-1"
		total, lines, err = scanReadPass(ctx, file, start, limit, true)
	}
	return total, encoding, lines, err
}

func scanReadPass(ctx context.Context, file *os.File, start, limit int, latin1 bool) (int, []string, error) {
	if _, err := file.Seek(0, io.SeekStart); err != nil {
		return 0, nil, fail("read_file: %s: %v", file.Name(), err)
	}
	remaining := &io.LimitedReader{R: contextReader{ctx, file}, N: maxReadBytes + 1}
	const blockSize = 64 << 10
	reader := bufio.NewReaderSize(remaining, blockSize)
	var lines []string
	var line strings.Builder
	var total, chars int
	var pendingCR bool
	inWindow := func() bool { return total >= start && total-start < limit }
	finishLine := func() {
		if inWindow() {
			if chars > maxLineChars {
				fmt.Fprintf(&line, "… [line truncated: +%d chars over MAX_LINE_BYTES]", chars-maxLineChars)
			}
			lines = append(lines, line.String())
			line.Reset()
		}
		total++
		chars = 0
	}
	if !latin1 {
		if head, _ := reader.Peek(3); bytes.Equal(head, []byte("\ufeff")) {
			_, _ = reader.Discard(3)
		}
	}
	for {
		block, err := reader.Peek(blockSize)
		chunk := block
		for len(chunk) > 0 {
			n := 0
			for n < len(chunk) && chunk[n] >= ' ' && chunk[n] < utf8.RuneSelf {
				n++
			}
			if n > 0 {
				if chars < maxLineChars && inWindow() {
					line.Write(chunk[:min(n, maxLineChars-chars)])
				}
				chars += n
				pendingCR = false
				chunk = chunk[n:]
				if len(chunk) == 0 {
					break
				}
			}
			ch, width := rune(chunk[0]), 1
			if !latin1 && ch >= utf8.RuneSelf {
				ch, width = utf8.DecodeRune(chunk)
				if ch == utf8.RuneError && width == 1 {
					if err == nil && !utf8.FullRune(chunk) {
						break // Keep a partial rune in the buffer for the next peek.
					}
					return 0, nil, errReadEncoding
				}
			}
			chunk = chunk[width:]
			skipLF := pendingCR && ch == '\n'
			pendingCR = ch == '\r'
			if skipLF {
				continue
			}
			switch ch {
			case '\n', '\r', '\v', '\f', '\x1c', '\x1d', '\x1e', '\u0085', '\u2028', '\u2029':
				finishLine()
			default:
				if chars < maxLineChars && inWindow() {
					line.WriteRune(ch)
				}
				chars++
			}
		}
		_, _ = reader.Discard(len(block) - len(chunk))
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return 0, nil, fail("read_file: %s: %v", file.Name(), err)
		}
	}
	if remaining.N == 0 {
		return 0, nil, readTooLarge(file.Name(), maxReadBytes+1)
	}
	if chars > 0 {
		finishLine()
	}
	return total, lines, nil
}
