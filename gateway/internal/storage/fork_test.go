package storage

import (
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func forkFixture() ForkContent {
	parent, prompt := "parent", "  preserved\n第二行\n"
	return ForkContent{
		Metadata: Metadata{ForkedFrom: &parent, AppendSystemPrompt: &prompt},
		Records:  []json.RawMessage{json.RawMessage(`{"uuid":"fork-user","role":"user","content":"original history"}`)},
	}
}

func TestFileForkMetadataFailureNeverPublishes(t *testing.T) {
	root := t.TempDir()
	store := openForkTestFile(t, root)
	const id = "child"
	var staged string
	store.syncHistory = func(file *os.File) error {
		if err := file.Sync(); err != nil {
			return err
		}
		staged = filepath.Dir(file.Name())
		// The staged history can be installed. The metadata's regular file
		// cannot be renamed over this directory, even when tests run as root.
		return os.Mkdir(filepath.Join(staged, metadataFile), 0o700)
	}
	stage, err := store.StageFork(t.Context(), forkFixture())
	if stage != nil || err == nil || !strings.Contains(err.Error(), "stage fork metadata") {
		t.Fatalf("metadata failure: stage=%v, error=%v", stage, err)
	}
	if _, err := os.Lstat(staged); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("failed stage remains at %q: %v", staged, err)
	}
	fresh := openForkTestFile(t, root)
	assertForkAbsent(t, fresh, id)
	stage, err = fresh.StageFork(t.Context(), forkFixture())
	if err != nil {
		t.Fatal(err)
	}
	defer stage.Discard()
	assertForkAbsent(t, fresh, id)
	log, err := stage.Publish(t.Context(), id)
	if err != nil {
		t.Fatal(err)
	}
	assertCompleteFileFork(t, fresh, id)
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"uuid":"next","role":"user"}`)}); err != nil || result != Committed {
		t.Fatalf("published log cannot append: %v, %v", result, err)
	}
}

func TestFileForkStopsHistoryWritesOnCancellation(t *testing.T) {
	const total = 4
	for _, test := range []struct {
		name                  string
		wantWrites, wantSyncs int
	}{
		{name: "after first record", wantWrites: 1},
		{name: "after final record", wantWrites: total},
		{name: "during history sync", wantWrites: total, wantSyncs: 1},
	} {
		t.Run(test.name, func(t *testing.T) {
			root := t.TempDir()
			store := openForkTestFile(t, root)
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			var writes, syncs int
			store.writeHistory = func(file *os.File, line []byte) (int, error) {
				n, err := file.Write(line)
				writes++
				if test.wantSyncs == 0 && writes == test.wantWrites {
					cancel()
				}
				return n, err
			}
			store.syncHistory = func(file *os.File) error {
				syncs++
				if test.wantSyncs != 0 {
					cancel()
				}
				return file.Sync()
			}
			content := forkFixture()
			line := content.Records[0]
			for len(content.Records) < total {
				content.Records = append(content.Records, line)
			}
			stage, err := store.StageFork(ctx, content)
			if stage != nil || !errors.Is(err, context.Canceled) {
				t.Fatalf("canceled stage: %v, %v", stage, err)
			}
			if writes != test.wantWrites || syncs != test.wantSyncs {
				t.Errorf("canceled stage wrote %d records and synced %d times, want %d writes and %d syncs", writes, syncs, test.wantWrites, test.wantSyncs)
			}
			if entries, err := os.ReadDir(root); err != nil || len(entries) != 0 {
				t.Fatalf("canceled stage left paths: %v, %v", entries, err)
			}
		})
	}
}

func TestFileForkAbandonedStageAndCollision(t *testing.T) {
	root := t.TempDir()
	store := openForkTestFile(t, root)
	abandoned := filepath.Join(root, forkStagePrefix+"abandoned")
	if err := os.Mkdir(abandoned, 0o700); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{historyFile, metadataFile} {
		if err := os.WriteFile(filepath.Join(abandoned, name), forkFixture().Records[0], 0o600); err != nil {
			t.Fatal(err)
		}
	}
	assertForkAbsent(t, store, "child")
	if _, err := store.ResolveID(filepath.Base(abandoned)); !errors.Is(err, ErrInvalidName) {
		t.Fatalf("abandoned directory accepted as an ID: %v", err)
	}
	stage, err := store.StageFork(t.Context(), forkFixture())
	if err != nil {
		t.Fatal(err)
	}
	defer stage.Discard()
	if _, err := os.Lstat(abandoned); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("abandoned directory remained: %v", err)
	}

	const id = "child"
	claim := filepath.Join(root, id)
	if err := os.Mkdir(claim, 0o700); err != nil {
		t.Fatal(err)
	}
	before, err := os.Stat(claim)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := stage.Publish(t.Context(), id); !errors.Is(err, fs.ErrExist) {
		t.Fatalf("publication over empty claim: %v", err)
	}
	after, err := os.Stat(claim)
	if err != nil || !os.SameFile(before, after) {
		t.Fatalf("original claim was replaced: %v", err)
	}
	if err := os.Remove(claim); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, err := stage.Publish(ctx, id); !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled publication: %v", err)
	}
	assertForkAbsent(t, store, id)

	second, err := store.StageFork(t.Context(), forkFixture())
	if err != nil {
		t.Fatal(err)
	}
	defer second.Discard()
	results := make(chan error, 2)
	for _, stage := range []ForkStage{stage, second} {
		go func() {
			_, err := stage.Publish(t.Context(), id)
			results <- err
		}()
	}
	firstErr, secondErr := <-results, <-results
	if firstErr == nil {
		firstErr, secondErr = secondErr, firstErr
	}
	if !errors.Is(firstErr, fs.ErrExist) || secondErr != nil {
		t.Fatalf("concurrent publication: %v, %v", firstErr, secondErr)
	}
	assertCompleteFileFork(t, store, id)
	if err := store.Archive(id, time.Now()); err != nil {
		t.Fatal(err)
	}
	third, err := store.StageFork(t.Context(), forkFixture())
	if err != nil {
		t.Fatal(err)
	}
	defer third.Discard()
	if _, err := third.Publish(t.Context(), id); !errors.Is(err, fs.ErrExist) {
		t.Fatalf("publication over archived session: %v", err)
	}
	assertForkAbsent(t, store, id)
}

func TestMemoryForkStagePublishesOneCompleteSession(t *testing.T) {
	store := NewMemory()
	const id = "child"
	stage, err := store.StageFork(t.Context(), forkFixture())
	if err != nil {
		t.Fatal(err)
	}
	defer stage.Discard()
	if key, err := store.ResolveID(id); err != nil || key != "" {
		t.Fatalf("staged memory fork resolved to %q, %v", key, err)
	}
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, err := stage.Publish(ctx, id); !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled memory publication: %v", err)
	}
	if rows, err := store.ReadSummaries(t.Context(), nil); err != nil || len(rows) != 0 {
		t.Fatalf("staged memory fork listed: %+v, %v", rows, err)
	}
	if _, err := stage.Publish(t.Context(), id); err != nil {
		t.Fatal(err)
	}
	rows, err := store.ReadSummaries(t.Context(), nil)
	if err != nil || len(rows) != 1 || rows[0].ID != id || (rows[0].FirstUserMessage == nil || *rows[0].FirstUserMessage != "original history") ||
		rows[0].Metadata.ForkedFrom == nil || *rows[0].Metadata.ForkedFrom != "parent" {
		t.Fatalf("published memory fork: %+v, %v", rows, err)
	}
	other, err := store.StageFork(t.Context(), ForkContent{})
	if err != nil {
		t.Fatal(err)
	}
	defer other.Discard()
	if _, err := other.Publish(t.Context(), id); !errors.Is(err, fs.ErrExist) {
		t.Fatalf("memory collision: %v", err)
	}
}

func openForkTestFile(t *testing.T, root string) *FileStore {
	t.Helper()
	store, err := NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	return store
}

func assertForkAbsent(t *testing.T, store *FileStore, id string) {
	t.Helper()
	if key, err := store.ResolveID(id); err != nil || key != "" {
		t.Fatalf("unpublished fork resolved to %q, %v", key, err)
	}
	if rows, err := store.ReadSummaries(t.Context(), nil); err != nil || len(rows) != 0 {
		t.Fatalf("unpublished fork listed: %+v, %v", rows, err)
	}
	if exists, err := store.Exists(id); err != nil || exists {
		t.Fatalf("unpublished fork exists: %v, %v", exists, err)
	}
}

func assertCompleteFileFork(t *testing.T, store *FileStore, id string) {
	t.Helper()
	rows, err := store.ReadSummaries(t.Context(), nil)
	if err != nil || len(rows) != 1 || rows[0].ID != id || (rows[0].FirstUserMessage == nil || *rows[0].FirstUserMessage != "original history") {
		t.Fatalf("published file fork: %+v, %v", rows, err)
	}
	meta, err := store.LoadMetadata(id)
	if err != nil || meta == nil || meta.ForkedFrom == nil || *meta.ForkedFrom != "parent" ||
		meta.AppendSystemPrompt == nil || *meta.AppendSystemPrompt != *forkFixture().Metadata.AppendSystemPrompt {
		t.Fatalf("fork metadata: %+v, %v", meta, err)
	}
}
