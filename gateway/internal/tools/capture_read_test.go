package tools

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestBashCaptureSpillsUnicodeAndKeepsEndsAcrossWrites(t *testing.T) {
	capture := bashCapture{limits: BashCaptureLimits{MaxLength: 3, KeepChars: 2}, dir: t.TempDir()}
	defer capture.discard()
	for _, chunk := range []string{"a\xe7", "\x95\x8c", "b", "c\xf0", "\x9f\x92", ""} {
		if n, err := capture.Write([]byte(chunk)); err != nil || n != len(chunk) {
			t.Fatalf("write = %d, %v", n, err)
		}
	}
	text := capture.text(true)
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
	if data, err := os.ReadFile(spill.path); string(data) != "a" || err != nil || !spill.capped {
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
