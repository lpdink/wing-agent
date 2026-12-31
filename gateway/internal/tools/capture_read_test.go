package tools

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestBashCaptureSpillsUnicodeAndKeepsEndsAcrossWrites(t *testing.T) {
	capture := bashCapture{limits: captureLimits{MaxLength: 4, KeepChars: 2}, dir: t.TempDir()}
	defer capture.discard()
	for _, chunk := range []string{"a\xe7", "\x95\x8c", "b", "c\xf0", "\x9f\x92", ""} {
		if n, err := capture.Write([]byte(chunk)); err != nil || n != len(chunk) {
			t.Fatalf("write = %d, %v", n, err)
		}
	}
	text, _ := bashStreams(&capture, &bashCapture{}, true, false)
	if !strings.HasPrefix(text, "a界\n") || !strings.HasSuffix(text, "\nc�") ||
		!strings.Contains(text, "original length: 5 chars, stream cut off after 5 chars") {
		t.Fatalf("preview = %q", text)
	}
	path := capture.spill.path
	if bytes, err := os.ReadFile(path); string(bytes) != "a界bc�" || err != nil {
		t.Fatalf("spill = %q, %v", bytes, err)
	}
	capture.discard()
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Fatalf("discard: %v", err)
	}
}

func TestSpillKeepsCompleteUTF8AtByteCap(t *testing.T) {
	spill := openSpill(t.TempDir())
	defer spill.discard()
	spill.remaining = 3
	spill.write("a界b")
	spill.write("zzzz")
	spill.close()
	if data, err := os.ReadFile(spill.path); string(data) != "a" || err != nil || !spill.capped || !strings.Contains(spill.note(), "but capped at") {
		t.Fatalf("spill = %q, capped=%t, error=%v", data, spill.capped, err)
	}
}

func TestReadScansTheOpenFileAfterPathReplacement(t *testing.T) {
	path := filepath.Join(t.TempDir(), "read.txt")
	original := strings.Repeat("x", (64<<10)-1) + "\r\n" + "café\x85tail"
	if err := os.WriteFile(path, []byte(original), 0o600); err != nil {
		t.Fatal(err)
	}
	opened, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer opened.Close()
	total, encoding, _, err := scanReadFile(t.Context(), opened, 0, 0)
	if total != 3 || encoding != "latin-1" || err != nil {
		t.Fatalf("count = %d, %s, %v", total, encoding, err)
	}
	if err := os.WriteFile(path+".new", []byte("replacement"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(path+".new", path); err != nil {
		t.Fatal(err)
	}
	total, encoding, lines, err := scanReadFile(t.Context(), opened, total-2, 2)
	if total != 3 || encoding != "latin-1" || strings.Join(lines, ",") != "cafÃ©,tail" || err != nil {
		t.Fatalf("window = %d, %s, %q, %v", total, encoding, lines, err)
	}
}

func TestBashSpillFailureKeepsPreviewAndRemovesPartialFile(t *testing.T) {
	for _, stage := range []string{"write", "close"} {
		t.Run(stage, func(t *testing.T) {
			capture := bashCapture{limits: captureLimits{MaxLength: 3, KeepChars: 1}, dir: t.TempDir()}
			defer capture.discard()
			if _, err := capture.Write([]byte("前abc")); err != nil {
				t.Fatal(err)
			}
			if capture.spill == nil || capture.spill.file == nil {
				t.Fatal("output did not spill")
			}
			path := capture.spill.path
			if stage == "close" {
				capture.accept("後")
			}
			if err := capture.spill.file.Close(); err != nil {
				t.Fatal(err)
			}
			if stage == "write" {
				capture.accept("後")
			} else {
				capture.spill.close()
			}
			preview, _ := bashStreams(&capture, &bashCapture{}, false, false)
			if preview != "前\n... [truncated, original length: 5 chars, full result could not be saved to disk.]\n後" {
				t.Fatalf("preview=%q", preview)
			}
			if _, err := os.Stat(path); !os.IsNotExist(err) {
				t.Fatalf("partial spill: %v", err)
			}
			if got := (Output{Content: preview, budgeted: true}).ModelText(&Truncation{TempDir: capture.dir, MaxLength: 3, KeepChars: 1}); got != preview {
				t.Fatalf("truncated twice: %q", got)
			}
		})
	}
}

func TestBashSharedBudget(t *testing.T) {
	for _, tc := range []struct{ out, errOut, wantOut, wantErr int }{
		{24000, 0, 24000, 0}, {0, 24001, 0, 24000}, {23000, 1001, 22998, 1001}, {15000, 15000, 12000, 12000}, {51000, 51000, 12000, 12000}, {15, 26000, 15, 23984},
	} {
		limits := bashCaptureLimits(nil)
		out := bashCapture{limits: limits, dir: t.TempDir()}
		errOut := bashCapture{limits: limits, dir: out.dir}
		for i := 0; i < tc.out; i++ {
			out.accept("甲")
		}
		errOut.accept(strings.Repeat("乙", tc.errOut))
		a, b := bashStreams(&out, &errOut, false, false)
		if strings.Count(a, "甲") != tc.wantOut || strings.Count(b, "乙") != tc.wantErr {
			t.Fatalf("%+v: kept %d/%d", tc, strings.Count(a, "甲"), strings.Count(b, "乙"))
		}
		for _, c := range []*bashCapture{&out, &errOut} {
			if c.spill == nil {
				continue
			}
			data, err := os.ReadFile(c.spill.path)
			if err != nil || len(data) != 3*c.chars {
				t.Fatalf("saved %d bytes for %d chars: %v", len(data), c.chars, err)
			}
		}
	}
}

func TestBashPreviewLinesAndLimits(t *testing.T) {
	limits := bashCaptureLimits(&Truncation{MaxLength: 20, KeepChars: 100})
	out := bashCapture{limits: limits}
	out.accept("first line\npart\nlast line")
	a, _ := bashStreams(&out, &bashCapture{}, false, false)
	if !strings.HasPrefix(a, "first line\n...") || !strings.HasSuffix(a, "]\nlast line") {
		t.Fatalf("preview %q", a)
	}
	if got := bashCaptureLimits(&Truncation{MaxLength: -1, KeepChars: 2}); !got.perStream || got.MaxLength != disabledCaptureLimit || got.KeepChars != 2 {
		t.Fatal(got)
	}
	if got := bashCaptureLimits(&Truncation{MaxLength: 24_000, KeepChars: 200}); got.KeepChars != 12_000 {
		t.Fatal(got)
	}
}

func TestRawOutputCannotOptOutOfTruncation(t *testing.T) {
	out := Output{Content: markerPrefix + strings.Repeat("a", 200)}
	preview := out.ModelText(&Truncation{TempDir: t.TempDir(), MaxLength: 10, KeepChars: 5})
	if preview == out.Content || !strings.HasPrefix(preview, "... [\n") || !strings.HasSuffix(preview, "]\naaaaa") {
		t.Fatal(preview)
	}
}

func TestOrdinaryPreviewRespectsConfiguredEdges(t *testing.T) {
	out := Output{Content: strings.Repeat("甲", 1000)}
	preview := out.ModelText(&Truncation{TempDir: t.TempDir(), MaxLength: 120, KeepChars: 200})
	if strings.Count(preview, "甲") != 400 {
		t.Fatal(preview)
	}
}

func TestBashWholeLineCut(t *testing.T) {
	for _, tc := range []struct{ input, head, tail string }{
		{"aaaaa\nbbbb\nM\ncccc\nddddd", "aaaaa\nbbbb", "cccc\nddddd"},
		{"aaaaa\nbbbbx\nM\nycccc\nddddd", "aaaaa", "ddddd"},
		{"甲乙丙丁戊\n己庚辛壬\n中间部分\n末行保持原样甲乙丙丁", "甲乙丙丁戊\n己庚辛壬", "末行保持原样甲乙丙丁"},
	} {
		out := bashCapture{limits: captureLimits{MaxLength: 20, KeepChars: 10}}
		for _, r := range tc.input {
			out.accept(string(r))
		}
		a, _ := bashStreams(&out, &bashCapture{}, false, false)
		if !strings.HasPrefix(a, tc.head+"\n...") || !strings.HasSuffix(a, "]\n"+tc.tail) {
			t.Fatalf("unexpected preview %q", a)
		}
	}
}

func TestBashSafetyLimitIsPerStream(t *testing.T) {
	limits := bashCaptureLimits(&Truncation{MaxLength: -1, KeepChars: 2})
	// Keep the same mode with a small ceiling to exercise both paths cheaply.
	limits.MaxLength = 8
	out, diagnostic := bashCapture{limits: limits}, bashCapture{limits: limits}
	out.accept("012345678")
	diagnostic.accept("12345678")
	a, b := bashStreams(&out, &diagnostic, false, false)
	if !strings.HasPrefix(a, "01\n...") || !strings.HasSuffix(a, "\n78") || b != "12345678" {
		t.Fatalf("bad safety limit %q %q", a, b)
	}
}
