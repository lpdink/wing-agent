package tools

import (
	"context"
	"fmt"
	"os"
	"slices"
	"strings"
	"testing"
)

func TestScanReadFileSeparatorsAndEncoding(t *testing.T) {
	prefix := strings.Repeat("x", (64<<10)-1)
	for _, test := range []struct {
		name, text, encoding string
		lines                []string
	}{
		{"splitlines", "\ufeffa\nb\rc\r\nd\ve\ff\x1cg\x1dh\x1ei\u0085j\u2028k\u2029\u2029", "utf-8",
			[]string{"a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", ""}},
		{"split_crlf", prefix + "\r\n\r\n\ra\nend", "utf-8", []string{prefix, "", "", "a", "end"}},
		{"split_utf8", prefix + "\u2028\u2029�🌍\n", "utf-8", []string{prefix, "", "�🌍"}},
		{"incomplete_final_rune", "\ufefffirst\nsecond\u2028tail\xf0\x9f", "latin-1", []string{"ï»¿first", "secondâ\u0080¨tailð\u009f"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			file := newReadTestFile(t, test.text)
			total, encoding, lines, err := scanReadFile(t.Context(), file, 0, len(test.lines))
			if err != nil || total != len(test.lines) || encoding != test.encoding || !slices.Equal(lines, test.lines) {
				t.Fatalf("scan = %d lines, %s, %v, %q", total, encoding, err, lines)
			}
		})
	}
}

func TestScanReadFileTruncatesByCharacters(t *testing.T) {
	kept := strings.Repeat("界", maxLineChars-5) + "🌍abcd"
	file := newReadTestFile(t, kept+"ef界\r\ntail")
	total, encoding, lines, err := scanReadFile(t.Context(), file, 0, 2)
	want := kept + "… [line truncated: +3 chars over MAX_LINE_BYTES]"
	if err != nil || total != 2 || encoding != "utf-8" || !slices.Equal(lines, []string{want, "tail"}) {
		t.Fatalf("scan = %d lines, %s, %v, window size %d", total, encoding, err, len(lines))
	}
}

func TestScanReadFileChecksActualSizeAndCancellation(t *testing.T) {
	file := newReadTestFile(t, "start\n")
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, _, _, err := scanReadFile(ctx, file, 0, 0); err == nil || !strings.HasSuffix(err.Error(), ": context canceled") {
		t.Fatalf("canceled scan: %v", err)
	}

	// Grow the already open descriptor past the gate after a successful scan.
	if _, err := file.WriteAt([]byte("\n"), maxReadBytes-1); err != nil {
		t.Fatal(err)
	}
	total, _, _, err := scanReadFile(t.Context(), file, 0, 0)
	if err != nil || total != 2 {
		t.Fatalf("scan at gate = %d lines, %v", total, err)
	}
	if _, err := file.WriteAt([]byte("x"), maxReadBytes); err != nil {
		t.Fatal(err)
	}
	if _, _, _, err := scanReadFile(t.Context(), file, 0, 0); err != readTooLarge(file.Name(), maxReadBytes+1) {
		t.Fatalf("scan after growth: %v", err)
	}
}

func newReadTestFile(t *testing.T, text string) *os.File {
	t.Helper()
	file, err := os.CreateTemp(t.TempDir(), "read-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { file.Close() })
	if _, err := file.WriteString(text); err != nil {
		t.Fatal(err)
	}
	return file
}

func BenchmarkScanReadFile(b *testing.B) {
	const size = 32 << 20
	const logLine = "2026-12-15 00:00:00 - INFO - [sid] - wing/agent/react_loop.py:314 - " +
		"run with uuid='xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx' parent_uuid=None role='user' ts='2026-12-15T00:00:00.000000' "
	for _, test := range []struct {
		name, body, sep, want, encoding string
	}{
		{"ascii_log", logLine, "\n", logLine, "utf-8"},
		{"short_crlf", "x", "\r\n", "x", "utf-8"},
		{"utf8", strings.Repeat("café 世界 🌍 ", 12), "\u2028", strings.Repeat("café 世界 🌍 ", 12), "utf-8"},
		{"latin1", strings.Repeat("caf\xe9 ", 36), "\x85", strings.Repeat("café ", 36), "latin-1"},
		{"long_line", strings.Repeat("x", 64<<10), "", strings.Repeat("x", maxLineChars) +
			fmt.Sprintf("… [line truncated: +%d chars over MAX_LINE_BYTES]", size-maxLineChars), "utf-8"},
	} {
		b.Run(test.name, func(b *testing.B) {
			file, err := os.CreateTemp(b.TempDir(), "read-")
			if err != nil {
				b.Fatal(err)
			}
			defer file.Close()
			row := test.body + test.sep
			rowsPerBlock := max(1, (64<<10)/len(row))
			block := strings.Repeat(row, rowsPerBlock)
			blocks := (size + len(block) - 1) / len(block)
			for range blocks {
				if _, err := file.WriteString(block); err != nil {
					b.Fatal(err)
				}
			}
			wantTotal := blocks * rowsPerBlock
			if test.sep == "" {
				wantTotal = 1
			}
			ctx := b.Context()
			b.SetBytes(int64(blocks * len(block)))
			b.ReportAllocs()
			for b.Loop() {
				total, encoding, lines, err := scanReadFile(ctx, file, 0, 20)
				if err != nil || total != wantTotal || encoding != test.encoding || len(lines) != min(wantTotal, 20) || lines[0] != test.want {
					b.Fatalf("scan = %d lines, %s, window size %d, %v", total, encoding, len(lines), err)
				}
			}
		})
	}
}
