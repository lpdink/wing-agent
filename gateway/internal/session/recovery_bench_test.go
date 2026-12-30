package session

import (
	"bufio"
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type sessionFixtureInfo struct {
	totalBytes     int64
	oldRows        int
	tailRows       int
	tailBytes      int64
	activeMessages int
}

func writeSessionRecoveryFixture(tb testing.TB, root, id string, oldRows int, oldTarget, tailTarget int64) sessionFixtureInfo {
	tb.Helper()
	dir := filepath.Join(root, id)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		tb.Fatal(err)
	}
	metadata := `{"session_name":"recovery-bench","last_turn_end":"2026-06-01T12:00:00","last_turn_subtype":"success"}`
	if err := os.WriteFile(filepath.Join(dir, "metadata.json"), []byte(metadata), 0o600); err != nil {
		tb.Fatal(err)
	}
	file, err := os.Create(filepath.Join(dir, "history.jsonl"))
	if err != nil {
		tb.Fatal(err)
	}
	writer := bufio.NewWriterSize(file, 256<<10)
	var info sessionFixtureInfo
	write := func(line string) {
		n, err := writer.WriteString(line + "\n")
		if err != nil {
			tb.Fatal(err)
		}
		info.totalBytes += int64(n)
	}
	oldContent := (oldTarget - int64(oldRows)*120) / int64(oldRows)
	if oldRows > 0 && oldContent > 0 {
		oldPad := strings.Repeat("o", int(oldContent))
		parent := ""
		oldLast := ""
		for i := range oldRows {
			uuid := fmt.Sprintf("old-%06d", i)
			parentField := ""
			if parent != "" {
				parentField = `,"parent_uuid":"` + parent + `"`
			}
			if i%2 == 0 {
				write(`{"role":"user","uuid":"` + uuid + `"` + parentField + `,"content":"` + oldPad + `"}`)
			} else {
				write(`{"role":"assistant","uuid":"` + uuid + `"` + parentField + `,"content_blocks":[{"type":"text","text":"` + oldPad + `"}]}`)
			}
			parent, oldLast = uuid, uuid
		}
		summary := `{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"` + oldLast + `","content":"[Compact] prior history"}`
		write(summary)
		info.oldRows = oldRows
	}
	tailRows := int(tailTarget / 1700)
	if tailRows < 6 {
		tailRows = 6
	}
	tailRows = ((tailRows + 5) / 6) * 6
	cycles := tailRows / 6
	perCycle := tailTarget / int64(cycles)
	bodyBudget := perCycle - 6*120
	if bodyBudget < 4*64 {
		bodyBudget = 4 * 64
	}
	lens := [4]int{int(bodyBudget * 20 / 100), int(bodyBudget * 25 / 100), int(bodyBudget * 30 / 100), int(bodyBudget * 25 / 100)}
	pads := [4]string{strings.Repeat("u", lens[0]), strings.Repeat("c", lens[1]), strings.Repeat("t", lens[2]), strings.Repeat("a", lens[3])}
	parent := "summary"
	if info.oldRows == 0 {
		parent = ""
	}
	startTail := info.totalBytes
	messages := 0
	if info.oldRows > 0 {
		messages = 1
	}
	for i := range tailRows {
		kind := i % 6
		uuid := fmt.Sprintf("tail-%06d", i)
		parentField := ""
		if parent != "" {
			parentField = `,"parent_uuid":"` + parent + `"`
		}
		callID := fmt.Sprintf("tail-call-%06d", i)
		switch kind {
		case 0:
			write(`{"role":"user","uuid":"` + uuid + `"` + parentField + `,"content":"` + pads[0] + `"}`)
			messages++
		case 1:
			write(`{"role":"assistant","uuid":"` + uuid + `"` + parentField + `,"content_blocks":[{"type":"text","text":"` + pads[1] +
				`"},{"type":"tool_use","id":"` + callID + `","name":"Read","input":{}}]}`)
			messages++
		case 2:
			prevCall := fmt.Sprintf("tail-call-%06d", i-1)
			write(`{"role":"tool","uuid":"` + uuid + `"` + parentField + `,"tool_call_id":"` + prevCall + `","tool_success":true,"content":"` + pads[2] + `"}`)
			messages++
		case 3:
			write(`{"role":"assistant","uuid":"` + uuid + `"` + parentField + `,"content_blocks":[{"type":"text","text":"` + pads[3] + `"}]}`)
			messages++
		case 4:
			write(`{"role":"event","type":"done","uuid":"` + uuid + `"` + parentField + `,"ts":"2026-06-01T12:00:00"}`)
		case 5:
			write(`{"role":"event","type":"turn_result","subtype":"success","uuid":"` + uuid + `"` + parentField + `,"ts":"2026-06-01T12:00:00"}`)
		}
		parent = uuid
	}
	if err := writer.Flush(); err != nil {
		tb.Fatal(err)
	}
	if err := file.Close(); err != nil {
		tb.Fatal(err)
	}
	stat, err := os.Stat(filepath.Join(dir, "history.jsonl"))
	if err != nil {
		tb.Fatal(err)
	}
	if stat.Size() != info.totalBytes {
		tb.Fatalf("fixture accounting %d != file size %d", info.totalBytes, stat.Size())
	}
	info.tailRows = tailRows
	info.tailBytes = info.totalBytes - startTail
	info.activeMessages = messages
	return info
}

func readProcessRSS() int64 {
	data, err := os.ReadFile("/proc/self/statm")
	if err != nil {
		return 0
	}
	fields := strings.Fields(string(data))
	if len(fields) < 2 {
		return 0
	}
	pages, err := strconv.ParseInt(fields[1], 10, 64)
	if err != nil {
		return 0
	}
	return pages * int64(os.Getpagesize())
}

func BenchmarkColdResumeAndSyncSession(b *testing.B) {
	cases := []struct {
		name       string
		oldRows    int
		oldTarget  int64
		tailTarget int64
		pending    bool
	}{
		{"manager/tail0.1MiB", 30000, 52 << 20, 100 << 10, false},
		{"manager/tail1.36MiB", 30000, 52 << 20, 1360 << 10, false},
		{"manager/tail3MiB", 30000, 52 << 20, 3 << 20, false},
		{"manager/tail1.36MiB/pending-waiting", 30000, 52 << 20, 1360 << 10, true},
	}
	for _, tc := range cases {
		b.Run(tc.name, func(b *testing.B) {
			root := b.TempDir()
			const id = "recovery-bench"
			info := writeSessionRecoveryFixture(b, root, id, tc.oldRows, tc.oldTarget, tc.tailTarget)
			if tc.pending {
				pending := conversation.PendingCompact{
					StartUUID: "summary", EndUUID: "tail-000000",
					CompactContent: "[Compact] waiting", Timestamp: "2026-06-01T12:00:00",
				}
				raw, err := conversation.EncodePendingCompact(pending)
				if err != nil {
					b.Fatal(err)
				}
				store, err := storage.NewFile(root)
				if err != nil {
					b.Fatal(err)
				}
				log, err := store.OpenLog(id)
				if err != nil {
					b.Fatal(err)
				}
				if err := log.WriteAux(conversation.PendingCompactKey, raw); err != nil {
					log.Seal()
					b.Fatal(err)
				}
				log.Seal()
			}
			b.Run("resume", func(b *testing.B) {
				store, err := storage.NewFile(root)
				if err != nil {
					b.Fatal(err)
				}
				config := serviceConfig(b)
				ctx := b.Context()
				service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }})
				b.Cleanup(func() { _ = service.Close(context.Background()) })
				snap, err := service.Resume(ctx, id, Override{})
				if err != nil || len(snap.Messages) != info.activeMessages {
					b.Fatalf("warm resume: %d messages, %v; want %d", len(snap.Messages), err, info.activeMessages)
				}
				if _, err := service.Release(ctx, id); err != nil {
					b.Fatal(err)
				}
				b.ReportAllocs()
				b.ResetTimer()
				for b.Loop() {
					snap, err := service.Resume(ctx, id, Override{})
					if err != nil || len(snap.Messages) != info.activeMessages {
						b.Fatalf("cold resume: %d messages, %v; want %d", len(snap.Messages), err, info.activeMessages)
					}
					b.StopTimer()
					if _, err := service.Release(ctx, id); err != nil {
						b.Fatal(err)
					}
					b.StartTimer()
				}
				b.StopTimer()
				if _, err := service.Resume(ctx, id, Override{}); err != nil {
					b.Fatal(err)
				}
				runtime.GC()
				var stats runtime.MemStats
				runtime.ReadMemStats(&stats)
				b.ReportMetric(float64(stats.HeapAlloc)/(1<<20), "live-heap-MiB")
				if rss := readProcessRSS(); rss > 0 {
					b.ReportMetric(float64(rss)/(1<<20), "rss-MiB")
				}
				b.ReportMetric(float64(info.totalBytes)/(1<<20), "fixture-MiB")
				b.ReportMetric(float64(info.tailBytes)/(1<<20), "tail-MiB")
			})
			b.Run("sync_session", func(b *testing.B) {
				store, err := storage.NewFile(root)
				if err != nil {
					b.Fatal(err)
				}
				config := serviceConfig(b)
				ctx := b.Context()
				service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }})
				b.Cleanup(func() { _ = service.Close(context.Background()) })
				if _, err := service.Resume(ctx, id, Override{}); err != nil {
					b.Fatal(err)
				}
				b.ReportAllocs()
				b.ResetTimer()
				for b.Loop() {
					syncs := 0
					err := service.Subscribe(ctx, ctx, id, "bench", true, nil, func(events ...Event) bool {
						for _, event := range events {
							if event.Type == "sync_session" {
								syncs++
							}
						}
						return true
					})
					if err != nil || syncs != 1 {
						b.Fatalf("subscribe replay: syncs=%d err=%v", syncs, err)
					}
					b.StopTimer()
					service.Unsubscribe(ctx, id, "bench")
					b.StartTimer()
				}
			})
			b.Run("resume_sync_session", func(b *testing.B) {
				store, err := storage.NewFile(root)
				if err != nil {
					b.Fatal(err)
				}
				config := serviceConfig(b)
				ctx := b.Context()
				service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }})
				b.Cleanup(func() { _ = service.Close(context.Background()) })
				b.ReportAllocs()
				b.ResetTimer()
				for b.Loop() {
					snap, err := service.Resume(ctx, id, Override{})
					if err != nil || len(snap.Messages) != info.activeMessages {
						b.Fatalf("cold resume: %d messages, %v; want %d", len(snap.Messages), err, info.activeMessages)
					}
					syncs := 0
					err = service.Subscribe(ctx, ctx, id, "bench", true, nil, func(events ...Event) bool {
						for _, event := range events {
							if event.Type == "sync_session" {
								syncs++
							}
						}
						return true
					})
					if err != nil || syncs != 1 {
						b.Fatalf("cold subscribe replay: syncs=%d err=%v", syncs, err)
					}
					b.StopTimer()
					service.Unsubscribe(ctx, id, "bench")
					if _, err := service.Release(ctx, id); err != nil {
						b.Fatal(err)
					}
					b.StartTimer()
				}
			})
		})
	}
}
