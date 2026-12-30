package conversation

import (
	"bufio"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type observedWindow struct {
	*storage.HistorySnapshot
	file         *os.File
	reverseCalls int
	forwardRows  int
	reverseLines int
}

func (w *observedWindow) Close() {
	if w.file != nil {
		_ = w.file.Close()
		w.file = nil
	}
}

func (w *observedWindow) Reverse(yield func(line []byte, start int64) bool) error {
	w.reverseCalls++
	return w.HistorySnapshot.Reverse(func(line []byte, start int64) bool {
		w.reverseLines++
		return yield(line, start)
	})
}

func (w *observedWindow) ScanFrom(start int64, yield func(json.RawMessage) bool) error {
	return w.HistorySnapshot.ScanFrom(start, func(line json.RawMessage) bool {
		w.forwardRows++
		return yield(line)
	})
}

func writeFixtureFile(tb testing.TB, name string, oldRows int, oldTarget, tailTarget int64, complete bool) (string, recoveryFixtureInfo, int64) {
	tb.Helper()
	path := filepath.Join(tb.TempDir(), name)
	file, err := os.Create(path)
	if err != nil {
		tb.Fatal(err)
	}
	writer := bufio.NewWriterSize(file, 256<<10)
	var info recoveryFixtureInfo
	if complete {
		rows := int(tailTarget / 1700)
		if rows < 6 {
			rows = 6
		}
		rows = ((rows + 5) / 6) * 6
		built, contents, size := buildFixtureSegment("active", rows, tailTarget, "", true)
		messages := 0
		for i, row := range built {
			if _, err := writer.WriteString(row.line(contents[i]) + "\n"); err != nil {
				tb.Fatal(err)
			}
			if row.kind != rowEventDone && row.kind != rowEventResult {
				messages++
			}
		}
		info = recoveryFixtureInfo{totalBytes: size, tailRows: rows, tailBytes: size, activeMessages: messages}
	} else {
		info, err = writeRecoveryFixture(writer, oldRows, oldTarget, tailTarget)
		if err != nil {
			tb.Fatal(err)
		}
	}
	if err := writer.Flush(); err != nil {
		tb.Fatal(err)
	}
	if err := file.Close(); err != nil {
		tb.Fatal(err)
	}
	stat, err := os.Stat(path)
	if err != nil {
		tb.Fatal(err)
	}
	if complete {
		info.totalBytes = stat.Size()
	}
	if info.totalBytes != stat.Size() {
		tb.Fatalf("fixture accounting = %d, file size = %d", info.totalBytes, stat.Size())
	}
	return path, info, stat.Size()
}

func openObserved(tb testing.TB, path string, size int64) *observedWindow {
	tb.Helper()
	file, err := os.Open(path)
	if err != nil {
		tb.Fatal(err)
	}
	return &observedWindow{HistorySnapshot: storage.NewHistorySnapshot(file, size), file: file}
}

func TestRestoreWindowManagerReadsOnlyActiveTail(t *testing.T) {
	path, info, _ := writeFixtureFile(t, "manager.jsonl", 30000, 52<<20, 1360<<10, false)
	if info.oldRows != 30000 || info.tailRows < 800 || info.totalBytes < 50<<20 {
		t.Fatalf("manager fixture rows=%d tail=%d bytes=%d", info.oldRows, info.tailRows, info.totalBytes)
	}
	source := openObserved(t, path, info.totalBytes)
	defer source.Close()
	chain, end, err := RestoreWindow(source)
	if err != nil || chain == nil {
		t.Fatalf("restore: %v, %v", chain, err)
	}
	if source.reverseLines != info.tailRows+1 {
		t.Fatalf("decoded %d rows, want summary + %d tail rows", source.reverseLines, info.tailRows)
	}
	if got := len(chain.Window()); got != info.activeMessages {
		t.Fatalf("window messages = %d, want %d", got, info.activeMessages)
	}
	if end == nil || end.Subtype != "success" || end.Timestamp != "2026-06-01T12:00:00" {
		t.Fatalf("turn end = %+v", end)
	}
	if _, ok := chain.Find("old-000000"); ok {
		t.Fatal("old prefix entered the installed chain")
	}
	limit := info.tailBytes + info.summaryBytes + 2*64<<10
	if source.ReadBytes() > limit {
		t.Fatalf("read %d bytes, limit %d (tail %d, summary %d)", source.ReadBytes(), limit, info.tailBytes, info.summaryBytes)
	}
	if source.ReadBytes() >= info.totalBytes/10 {
		t.Fatalf("read %d of %d bytes; not proportional to the active tail", source.ReadBytes(), info.totalBytes)
	}
	t.Logf("manager rows=%d tail_rows=%d total=%d tail=%d read=%d decoded_rows=%d",
		info.oldRows, info.tailRows, info.totalBytes, info.tailBytes, source.ReadBytes(), source.reverseLines)
}

func TestRestoreWindowTailSizes(t *testing.T) {
	for _, tc := range []struct {
		name       string
		tailTarget int64
	}{
		{"0.1MiB", 100 << 10},
		{"1.36MiB", 1360 << 10},
		{"3MiB", 3 << 20},
	} {
		t.Run(tc.name, func(t *testing.T) {
			path, info, _ := writeFixtureFile(t, tc.name+".jsonl", 1200, 4<<20, tc.tailTarget, false)
			source := openObserved(t, path, info.totalBytes)
			defer source.Close()
			chain, _, err := RestoreWindow(source)
			if err != nil || chain == nil {
				t.Fatalf("restore: %v, %v", chain, err)
			}
			if source.reverseLines != info.tailRows+1 || len(chain.Window()) != info.activeMessages {
				t.Fatalf("decoded rows=%d window=%d, want %d/%d", source.reverseLines, len(chain.Window()), info.tailRows+1, info.activeMessages)
			}
			limit := info.tailBytes + info.summaryBytes + 2*64<<10
			if source.ReadBytes() > limit {
				t.Fatalf("read %d bytes, limit %d", source.ReadBytes(), limit)
			}
		})
	}
}

func TestRestoreWindowReadCostIndependentOfOldPrefix(t *testing.T) {
	smallPath, smallInfo, _ := writeFixtureFile(t, "small-old.jsonl", 1200, 2<<20, 1360<<10, false)
	largePath, largeInfo, _ := writeFixtureFile(t, "large-old.jsonl", 1200*8, 16<<20, 1360<<10, false)
	smallSource := openObserved(t, smallPath, smallInfo.totalBytes)
	defer smallSource.Close()
	smallChain, _, err := RestoreWindow(smallSource)
	if err != nil || smallChain == nil {
		t.Fatalf("small restore: %v", err)
	}
	largeSource := openObserved(t, largePath, largeInfo.totalBytes)
	defer largeSource.Close()
	largeChain, _, err := RestoreWindow(largeSource)
	if err != nil || largeChain == nil {
		t.Fatalf("large restore: %v", err)
	}
	if smallSource.ReadBytes() != largeSource.ReadBytes() {
		t.Fatalf("read bytes changed with old prefix: %d vs %d", smallSource.ReadBytes(), largeSource.ReadBytes())
	}
	if smallSource.reverseLines != largeSource.reverseLines || smallSource.reverseLines != largeInfo.tailRows+1 {
		t.Fatalf("decoded rows changed with old prefix: %d vs %d", smallSource.reverseLines, largeSource.reverseLines)
	}
	if len(smallChain.Window()) != len(largeChain.Window()) {
		t.Fatalf("window changed with old prefix: %d vs %d", len(smallChain.Window()), len(largeChain.Window()))
	}
}

func TestRestoreWindowCompleteWindowReadProportional(t *testing.T) {
	var reads []int64
	for _, size := range []int64{100 << 10, 1 << 20} {
		path, info, fileSize := writeFixtureFile(t, "complete.jsonl", 0, 0, size, true)
		source := openObserved(t, path, info.totalBytes)
		chain, _, err := RestoreWindow(source)
		if err != nil || chain == nil {
			source.Close()
			t.Fatalf("complete restore %d: %v", size, err)
		}
		if source.reverseLines != info.tailRows || len(chain.Window()) != info.activeMessages {
			t.Fatalf("complete restore rows=%d window=%d, want %d/%d", source.reverseLines, len(chain.Window()), info.tailRows, info.activeMessages)
		}
		if source.ReadBytes() > fileSize+2*64<<10 {
			t.Fatalf("complete window read %d bytes for %d file", source.ReadBytes(), fileSize)
		}
		reads = append(reads, source.ReadBytes())
		source.Close()
	}
	if reads[1] <= reads[0]*5 {
		t.Fatalf("complete-window reads are not proportional: %v", reads)
	}
}

func BenchmarkRestoreWindow(b *testing.B) {
	cases := []struct {
		name       string
		oldRows    int
		oldTarget  int64
		tailTarget int64
		complete   bool
	}{
		{"manager/tail0.1MiB/old52MiB", 30000, 52 << 20, 100 << 10, false},
		{"manager/tail1.36MiB/old52MiB", 30000, 52 << 20, 1360 << 10, false},
		{"manager/tail3MiB/old52MiB", 30000, 52 << 20, 3 << 20, false},
		{"ordinary/0.1MiB", 0, 0, 100 << 10, true},
		{"ordinary/1MiB", 0, 0, 1 << 20, true},
		{"ordinary/4MiB", 0, 0, 4 << 20, true},
	}
	for _, tc := range cases {
		b.Run(tc.name, func(b *testing.B) {
			path, info, _ := writeFixtureFile(b, "fixture.jsonl", tc.oldRows, tc.oldTarget, tc.tailTarget, tc.complete)
			var lastRead int64
			var lastRows, lastReverse int
			for b.Loop() {
				source := openObserved(b, path, info.totalBytes)
				chain, _, err := RestoreWindow(source)
				if err != nil || chain == nil {
					source.Close()
					b.Fatal(err)
				}
				lastRead, lastReverse = source.ReadBytes(), source.reverseLines
				lastRows = source.forwardRows
				if lastRows == 0 {
					lastRows = lastReverse
				}
				source.Close()
			}
			b.ReportAllocs()
			b.ReportMetric(float64(lastRead), "read-bytes/op")
			b.ReportMetric(float64(lastRows), "decoded-rows/op")
			b.ReportMetric(float64(lastReverse), "reverse-lines/op")
		})
	}
}

func BenchmarkRestoreFullDecode(b *testing.B) {
	cases := []struct {
		name       string
		oldRows    int
		oldTarget  int64
		tailTarget int64
		complete   bool
	}{
		{"manager/tail1.36MiB/old52MiB", 30000, 52 << 20, 1360 << 10, false},
		{"ordinary/0.1MiB", 0, 0, 100 << 10, true},
		{"ordinary/1MiB", 0, 0, 1 << 20, true},
		{"ordinary/4MiB", 0, 0, 4 << 20, true},
	}
	for _, tc := range cases {
		b.Run(tc.name, func(b *testing.B) {
			path, info, _ := writeFixtureFile(b, "fixture.jsonl", tc.oldRows, tc.oldTarget, tc.tailTarget, tc.complete)
			var lastRead int64
			var lastRows int
			for b.Loop() {
				source := openObserved(b, path, info.totalBytes)
				var decoder HistoryDecoder
				if err := source.ScanFrom(0, func(line json.RawMessage) bool {
					_ = decoder.AppendLine(line)
					return true
				}); err != nil {
					source.Close()
					b.Fatal(err)
				}
				chain, _ := decoder.Restore()
				if chain == nil || len(chain.Window()) == 0 && info.activeMessages != 0 {
					source.Close()
					b.Fatal("full decode returned no window")
				}
				lastRead, lastRows = source.ReadBytes(), source.forwardRows
				source.Close()
			}
			b.ReportAllocs()
			b.ReportMetric(float64(lastRead), "read-bytes/op")
			b.ReportMetric(float64(lastRows), "decoded-rows/op")
		})
	}
}

func TestRetainedTurnEndWindowReadsOnlyTailOfSummaryLink(t *testing.T) {
	path, info, _ := writeFixtureFile(t, "retained.jsonl", 1200*8, 16<<20, 100<<10, false)
	source := openObserved(t, path, info.totalBytes)
	defer source.Close()
	chain, _, err := RestoreWindow(source)
	if err != nil || chain == nil {
		t.Fatalf("restore: %v, %v", chain, err)
	}
	before := source.ReadBytes()
	source.reverseCalls = 0
	end, err := RetainedTurnEndWindow(source, chain)
	if err != nil || end == nil || end.Subtype != "success" {
		t.Fatalf("retained turn end = %+v, %v", end, err)
	}
	if source.reverseCalls != 1 {
		t.Fatalf("retained lookup called Reverse %d times, want 1", source.reverseCalls)
	}
	added := source.ReadBytes() - before
	if limit := info.tailBytes + info.summaryBytes + 3*64<<10; added > limit {
		t.Fatalf("retained lookup read %d bytes, limit %d (tail %d, old %d)", added, limit, info.tailBytes, info.oldRows)
	}
	if added >= info.totalBytes/10 {
		t.Fatalf("retained lookup read %d of %d bytes", added, info.totalBytes)
	}
}
