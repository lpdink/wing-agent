package storage

import (
	"encoding/json"
	"fmt"
	"io/fs"
	"os"
	"slices"
	"testing"
	"time"
)

func directoryBenchmarkStore(b *testing.B, count int) (*FileStore, []string) {
	b.Helper()
	store, err := NewFile(b.TempDir())
	if err != nil {
		b.Fatal(err)
	}
	for i := range count {
		if err := os.Mkdir(pathIn(store.root, fmt.Sprintf("session-%05d", i)), 0o755); err != nil {
			b.Fatal(err)
		}
	}
	root, err := os.Open(store.root)
	if err != nil {
		b.Fatal(err)
	}
	defer root.Close()
	names, err := root.Readdirnames(-1)
	if err != nil {
		b.Fatal(err)
	}
	return store, names
}

func BenchmarkSessionDirectoryLookup(b *testing.B) {
	for _, count := range []int{100, 10_000} {
		b.Run(fmt.Sprint(count), func(b *testing.B) {
			store, names := directoryBenchmarkStore(b, count)
			for _, tc := range []struct {
				label, lookup, want string
				position            int
			}{
				{"first", names[0], names[0], 1},
				{"middle", names[count/2], names[count/2], count/2 + 1},
				{"last", names[count-1], names[count-1], count},
				{"alias", "./" + names[count/2], names[count/2], 0},
				{"missing", "missing", "", 0},
			} {
				b.Run(tc.label, func(b *testing.B) {
					b.ReportAllocs()
					for b.Loop() {
						if got, err := diskName(store.root, tc.lookup, fs.ModeDir); err != nil || got != tc.want {
							b.Fatalf("lookup %q = %q, %v", tc.lookup, got, err)
						}
					}
					if tc.position != 0 {
						b.ReportMetric(float64(tc.position), "match-entry")
					}
				})
			}
		})
	}
}

func BenchmarkSessionDirectoryWrites(b *testing.B) {
	for _, count := range []int{100, 10_000} {
		b.Run(fmt.Sprint(count), func(b *testing.B) {
			store, names := directoryBenchmarkStore(b, count)
			for _, tc := range []struct{ label, id string }{
				{"first", names[0]}, {"middle", names[count/2]}, {"last", names[count-1]},
			} {
				b.Run(tc.label, func(b *testing.B) {
					log := directoryBenchmarkLog(b, store, tc.id)
					meta := Metadata{Tags: []string{"benchmark"}}
					var appendTimes, saveTimes []time.Duration
					b.ReportAllocs()
					for b.Loop() {
						start := time.Now()
						result, err := log.AppendBatch(directoryBenchmarkRecords)
						appendTimes = append(appendTimes, time.Since(start))
						if result != Committed || err != nil {
							b.Fatalf("append = %v, %v", result, err)
						}
						start = time.Now()
						err = store.SaveMetadata(tc.id, meta)
						saveTimes = append(saveTimes, time.Since(start))
						if err != nil {
							b.Fatal(err)
						}
					}
					b.ReportMetric(directoryBenchmarkP95(appendTimes), "append-p95-ns/op")
					b.ReportMetric(directoryBenchmarkP95(saveTimes), "save-p95-ns/op")
				})
			}
		})
	}
}

func BenchmarkSessionDirectoryConcurrentArchive(b *testing.B) {
	for _, count := range []int{100, 10_000} {
		b.Run(fmt.Sprint(count), func(b *testing.B) {
			store, names := directoryBenchmarkStore(b, count)
			log := directoryBenchmarkLog(b, store, names[count/2])
			archiveID := names[0]
			at := time.Unix(1_700_000_000, 0)
			var archiveTimes []time.Duration
			b.ReportAllocs()
			for b.Loop() {
				done := make(chan error, 1)
				go func() {
					result, err := log.AppendBatch(directoryBenchmarkRecords)
					if result != Committed || err != nil {
						err = fmt.Errorf("append = %v, %v", result, err)
					}
					done <- err
				}()
				start := time.Now()
				err := store.Archive(archiveID, at)
				archiveTimes = append(archiveTimes, time.Since(start))
				if appendErr := <-done; appendErr != nil {
					b.Fatal(appendErr)
				}
				if err != nil {
					b.Fatal(err)
				}
				b.StopTimer()
				if err := store.Unarchive(archiveID); err != nil {
					b.Fatal(err)
				}
				b.StartTimer()
			}
			b.ReportMetric(directoryBenchmarkP95(archiveTimes), "archive-p95-ns/op")
		})
	}
}

var directoryBenchmarkRecords = []json.RawMessage{json.RawMessage(`{"role":"user","content":"benchmark"}`)}

func directoryBenchmarkLog(b *testing.B, store *FileStore, id string) MessageLog {
	b.Helper()
	log, err := store.OpenLog(id)
	if err != nil {
		b.Fatal(err)
	}
	if result, err := log.AppendBatch(directoryBenchmarkRecords); result != Committed || err != nil {
		b.Fatalf("initialize history = %v, %v", result, err)
	}
	return log
}

func directoryBenchmarkP95(times []time.Duration) float64 {
	slices.Sort(times)
	return float64(times[(len(times)*95+99)/100-1].Nanoseconds())
}
