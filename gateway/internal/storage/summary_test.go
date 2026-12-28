package storage

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestSummaryDropsRenamedDirectoryOnCaseInsensitiveVolume(t *testing.T) {
	for _, lockedID := range []string{"a-session", "z-session"} {
		t.Run(lockedID, func(t *testing.T) {
			store, err := NewFile(t.TempDir())
			must(t, err)
			const oldID, newID, healthyID = "a-session", "A-SESSION", "z-session"
			for _, id := range []string{oldID, healthyID} {
				must(t, store.SaveMetadata(id, Metadata{Tags: []string{"visible"}}))
			}
			oldPath, newPath := filepath.Join(store.root, oldID), filepath.Join(store.root, newID)
			if _, err := os.Stat(newPath); errors.Is(err, os.ErrNotExist) {
				t.Skip("case-insensitive volume required for alias lookup")
			} else {
				must(t, err)
			}
			// The scan has captured the exact entries when it asks for this
			// per-session lock. Holding z-session also lets a-session's summary
			// finish before we rename its directory.
			store.layout.RLock()
			unlock := store.lockCanonical(lockedID)
			defer func() {
				if unlock != nil {
					unlock()
				}
			}()
			ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
			defer cancel()
			type result struct {
				rows []Summary
				err  error
			}
			done := make(chan result, 1)
			go func() {
				rows, err := store.ReadSummaries(ctx, []string{oldID, healthyID})
				done <- result{rows, err}
			}()
			awaitSummaryLock(t, ctx, store, lockedID)
			intermediate := filepath.Join(store.root, "renaming")
			must(t, os.Rename(oldPath, intermediate))
			must(t, os.Rename(intermediate, newPath))
			if before, err := os.Stat(oldPath); err != nil {
				t.Fatal(err)
			} else if after, err := os.Stat(newPath); err != nil || !os.SameFile(before, after) {
				t.Fatalf("old spelling did not resolve to the renamed directory: %v", err)
			}
			unlock()
			unlock = nil
			select {
			case got := <-done:
				if got.err != nil || len(got.rows) != 1 || got.rows[0].ID != healthyID {
					t.Fatalf("racing summary: %+v, %v", got.rows, got.err)
				}
			case <-ctx.Done():
				t.Fatal(ctx.Err())
			}
			rows, err := store.ReadSummaries(t.Context(), []string{newID})
			if err != nil || len(rows) != 1 || rows[0].ID != newID {
				t.Fatalf("renamed summary: %+v, %v", rows, err)
			}
		})
	}
}

func awaitSummaryLock(t *testing.T, ctx context.Context, store *FileStore, id string) {
	t.Helper()
	ticker := time.NewTicker(time.Millisecond)
	defer ticker.Stop()
	for {
		store.locksMu.Lock()
		waiting := store.locks[id].users > 1
		store.locksMu.Unlock()
		if waiting {
			return
		}
		select {
		case <-ctx.Done():
			t.Fatalf("summary did not reach the per-session lock: %v", ctx.Err())
		case <-ticker.C:
		}
	}
}

func TestSummaryRejectsReplacementDirectory(t *testing.T) {
	ctx := t.Context()
	store, err := NewFile(t.TempDir())
	must(t, err)
	const id = "original"
	must(t, store.SaveMetadata(id, Metadata{Tags: []string{"old"}}))
	root, err := os.OpenRoot(store.root)
	must(t, err)
	defer root.Close()
	entries, err := summaryDirectories(ctx, root, nil)
	must(t, err)
	must(t, root.Rename(id, "moved"))
	must(t, store.SaveMetadata(id, Metadata{Tags: []string{"new"}}))
	row, err := store.readSummary(ctx, root, id, entries[id], false)
	if err != nil || row != nil {
		t.Fatalf("stale identity read replacement data: %+v, %v", row, err)
	}
	rows, err := store.ReadSummaries(t.Context(), []string{id})
	if err != nil || len(rows) != 1 || len(rows[0].Metadata.Tags) != 1 || rows[0].Metadata.Tags[0] != "new" {
		t.Fatalf("fresh selection missed replacement: %+v, %v", rows, err)
	}
}

func TestSummaryHistoryScanObservesCancellation(t *testing.T) {
	file, err := os.CreateTemp(t.TempDir(), "history")
	must(t, err)
	defer file.Close()
	line := `{"role":"assistant","content":"` + strings.Repeat("x", 8192) + "\"}\n"
	_, err = file.WriteString(line + line)
	must(t, err)
	_, err = file.Seek(0, 0)
	must(t, err)
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	seen := 0
	err = scanHistory(summaryReader{ctx, file}, int64(2*len(line)), func(json.RawMessage) bool {
		seen++
		cancel()
		return true
	})
	if !errors.Is(err, context.Canceled) || seen != 1 {
		t.Fatalf("history scan returned %v after %d rows", err, seen)
	}
}
