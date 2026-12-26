package terminal

import (
	"bytes"
	"strings"
	"testing"
	"unicode/utf8"
)

func TestHistoryEvictsEntireLines(t *testing.T) {
	var h history
	h.append([]byte("old\r\n" + strings.Repeat("retained\r\n", historyLines-1)))
	if h.truncated {
		t.Fatal("exactly 5000 lines should fit")
	}
	h.append([]byte("partial"))
	want := resetScreen + truncated + strings.Repeat("retained\r\n", historyLines-1) + "partial"
	if got := h.replay(); !h.truncated || !bytes.Equal(got, []byte(want)) {
		t.Fatalf("unexpected history after eviction, %d bytes", len(got))
	}
}

func TestHistoryEvictsBytesAtUTF8Boundary(t *testing.T) {
	var h history
	h.append([]byte("\xe7"))
	h.append(append([]byte("\x95\x8c"), bytes.Repeat([]byte{'x'}, historyBytes-2)...))
	replay := h.replay()
	prefix := []byte(resetScreen + truncated)
	if !h.truncated || !bytes.HasPrefix(replay, prefix) || !utf8.Valid(replay) || len(replay)-len(prefix) != historyBytes-2 {
		t.Fatalf("bad UTF-8 cutoff after eviction, %d bytes after prefix", len(replay)-len(prefix))
	}
}

func TestHistoryCoalescesAndOwnsSmallReads(t *testing.T) {
	var h history
	buffer := []byte("ab")
	for range historyBlock + 7 {
		h.append(buffer)
	}
	buffer[0] = 'x'
	if len(h.chunks) != 3 {
		t.Fatalf("small reads created %d blocks, want 3", len(h.chunks))
	}
	if want := resetScreen + strings.Repeat("ab", historyBlock+7); string(h.replay()) != want {
		t.Fatal("retained history changed when the read buffer was reused")
	}
}
