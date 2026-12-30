package storage

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"strings"
	"testing"
)

type reverseLine struct {
	line  string
	start int64
}

func expectedReverse(data []byte) []reverseLine {
	var lines []reverseLine
	for pos := 0; pos < len(data); {
		next := bytes.IndexByte(data[pos:], '\n')
		end := len(data)
		if next >= 0 {
			end = pos + next
		}
		lines = append(lines, reverseLine{string(data[pos:end]), int64(pos)})
		if next < 0 {
			break
		}
		pos = end + 1
	}
	for i, j := 0, len(lines)-1; i < j; i, j = i+1, j-1 {
		lines[i], lines[j] = lines[j], lines[i]
	}
	return lines
}

func TestHistorySnapshotReverseLines(t *testing.T) {
	long := strings.Repeat("x", 200<<10)
	boundary := strings.Repeat("y", 64<<10-5)
	for _, tc := range []struct {
		name string
		data string
	}{
		{"empty", ""},
		{"single no newline", "alpha"},
		{"single newline", "alpha\n"},
		{"two lines", "alpha\nbeta"},
		{"two lines newline", "alpha\nbeta\n"},
		{"blank lines", "\n\nalpha\n\nbeta\n"},
		{"crlf", "alpha\r\nbeta\r\n"},
		{"long line", long + "\nshort\n"},
		{"boundary", boundary + "\nnext\n"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			snapshot := NewHistorySnapshot(bytes.NewReader([]byte(tc.data)), int64(len(tc.data)))
			want := expectedReverse([]byte(tc.data))
			var got []reverseLine
			if err := snapshot.Reverse(func(line []byte, start int64) bool {
				got = append(got, reverseLine{string(line), start})
				return true
			}); err != nil {
				t.Fatal(err)
			}
			if len(got) != len(want) {
				t.Fatalf("got %d lines %+v, want %d %+v", len(got), got, len(want), want)
			}
			for i := range want {
				if got[i] != want[i] {
					t.Fatalf("line %d = %+v, want %+v", i, got[i], want[i])
				}
			}
		})
	}
}

func TestHistorySnapshotReverseStopsEarly(t *testing.T) {
	data := []byte("a\nb\nc\nd\n")
	snapshot := NewHistorySnapshot(bytes.NewReader(data), int64(len(data)))
	var got []string
	if err := snapshot.Reverse(func(line []byte, _ int64) bool {
		got = append(got, string(line))
		return len(got) < 2
	}); err != nil {
		t.Fatal(err)
	}
	if strings.Join(got, ",") != "d,c" {
		t.Fatalf("lines = %q", got)
	}
}

type failingReaderAt struct {
	data []byte
	fail int64
	err  error
}

func (r failingReaderAt) ReadAt(p []byte, off int64) (int, error) {
	if off < r.fail {
		return 0, r.err
	}
	if off >= int64(len(r.data)) {
		return 0, io.EOF
	}
	return copy(p, r.data[off:]), nil
}

func TestHistorySnapshotReadFailures(t *testing.T) {
	data := []byte("first\nsecond\n" + strings.Repeat("z", 80<<10) + "\n")
	failure := errors.New("disk failure")
	snapshot := NewHistorySnapshot(failingReaderAt{data: data, fail: 80000, err: failure}, int64(len(data)))
	if err := snapshot.Reverse(func([]byte, int64) bool { return true }); !errors.Is(err, failure) {
		t.Fatalf("reverse error = %v", err)
	}
	truncated := NewHistorySnapshot(bytes.NewReader(data[:len(data)-100]), int64(len(data)))
	if err := truncated.Reverse(func([]byte, int64) bool { return true }); !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatalf("truncated reverse error = %v", err)
	}
	if _, err := truncated.ReadAt(make([]byte, 10), int64(len(data)-5)); !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatalf("truncated ReadAt error = %v", err)
	}
	if _, err := truncated.ReadAt(make([]byte, 1), -1); err == nil {
		t.Fatal("negative offset accepted")
	}
}

func TestHistorySnapshotScanFromReadsNormalizedRange(t *testing.T) {
	first := `{"uuid":"first","role":"user","content":"one"}`
	nonfinite := `{"uuid":"legacy","role":"user","diagnostic":NaN,"content":"two"}`
	last := `{"uuid":"last","role":"user","parent_uuid":"legacy","content":"three"}`
	data := []byte(first + "\n" + nonfinite + "\n" + last + "\n")
	snapshot := NewHistorySnapshot(bytes.NewReader(data), int64(len(data)))
	start := int64(len(first) + 1)
	var rows []string
	if err := snapshot.ScanFrom(start, func(line json.RawMessage) bool {
		rows = append(rows, string(line))
		return true
	}); err != nil {
		t.Fatal(err)
	}
	if len(rows) != 2 || !strings.Contains(rows[0], `"diagnostic":null`) || rows[1] != last {
		t.Fatalf("rows = %q", rows)
	}
	if snapshot.ReadBytes() != int64(len(data))-start {
		t.Fatalf("read bytes = %d, want %d", snapshot.ReadBytes(), int64(len(data))-start)
	}
	read := NewHistorySnapshot(bytes.NewReader(data), int64(len(data)))
	buf := make([]byte, 5)
	if n, err := read.Read(buf); err != nil || n != 5 || string(buf) != first[:5] || read.ReadBytes() != 5 {
		t.Fatalf("Read = %d, %q, %v, count=%d", n, buf, err, read.ReadBytes())
	}
	empty := NewHistorySnapshot(bytes.NewReader(data), int64(len(data)))
	if err := empty.ScanFrom(int64(len(data)), func(json.RawMessage) bool {
		t.Fatal("unexpected row at end")
		return false
	}); err != nil {
		t.Fatal(err)
	}
	if err := empty.ScanFrom(int64(len(data))+1, func(json.RawMessage) bool { return true }); !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatalf("past-end scan error = %v", err)
	}
	truncated := NewHistorySnapshot(bytes.NewReader(data[:len(data)-10]), int64(len(data)))
	if err := truncated.ScanFrom(start, func(json.RawMessage) bool { return true }); !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatalf("truncated scan error = %v", err)
	}
	failure := errors.New("disk failure")
	failing := NewHistorySnapshot(failingReaderAt{data: data, fail: 1, err: failure}, int64(len(data)))
	if err := failing.ScanFrom(0, func(json.RawMessage) bool { return true }); !errors.Is(err, failure) {
		t.Fatalf("scan read error = %v", err)
	}
}

type eofReaderAt struct{ data []byte }

func (r eofReaderAt) ReadAt(p []byte, off int64) (int, error) {
	if off < 0 || off >= int64(len(r.data)) {
		return 0, io.EOF
	}
	n := copy(p, r.data[off:])
	if n > 0 {
		return n, io.EOF
	}
	return 0, io.EOF
}

func TestHistorySnapshotSizeReadAtAndReverseEdges(t *testing.T) {
	data := []byte("head\ntail")
	snapshot := NewHistorySnapshot(bytes.NewReader(data), int64(len(data)))
	if snapshot.Size() != int64(len(data)) || snapshot.ReadBytes() != 0 {
		t.Fatalf("size=%d read=%d", snapshot.Size(), snapshot.ReadBytes())
	}
	for _, off := range []int64{int64(len(data)), int64(len(data)) + 5} {
		if n, err := snapshot.ReadAt(make([]byte, 2), off); n != 0 || !errors.Is(err, io.EOF) {
			t.Fatalf("ReadAt(%d) = %d, %v", off, n, err)
		}
	}
	buf := make([]byte, 8)
	if n, err := snapshot.ReadAt(buf, int64(len(data)-4)); n != 4 || !errors.Is(err, io.EOF) || string(buf[:n]) != "tail" {
		t.Fatalf("short ReadAt = %d, %q, %v", n, buf[:n], err)
	}
	if n, err := NewHistorySnapshot(eofReaderAt{data: data}, int64(len(data))).ReadAt(make([]byte, len(data)), 0); err != nil || n != len(data) {
		t.Fatalf("full EOF ReadAt = %d, %v", n, err)
	}

	mid := "first\n" + strings.Repeat("m", 130<<10) + "\nlast\n"
	rev := NewHistorySnapshot(bytes.NewReader([]byte(mid)), int64(len(mid)))
	var lines []string
	if err := rev.Reverse(func(line []byte, _ int64) bool {
		lines = append(lines, string(line))
		return true
	}); err != nil {
		t.Fatal(err)
	}
	if len(lines) != 3 || lines[0] != "last" || lines[1] != strings.Repeat("m", 130<<10) || lines[2] != "first" {
		t.Fatalf("cross-chunk reverse lines=%d", len(lines))
	}
	early := NewHistorySnapshot(bytes.NewReader([]byte("first\nlast")), int64(len("first\nlast")))
	var seen []string
	if err := early.Reverse(func(line []byte, _ int64) bool {
		seen = append(seen, string(line))
		return len(seen) < 2
	}); err != nil {
		t.Fatal(err)
	}
	if len(seen) != 2 || seen[0] != "last" || seen[1] != "first" {
		t.Fatalf("early stop final line = %q", seen)
	}
}
