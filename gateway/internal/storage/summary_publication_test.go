package storage

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"sync"
	"testing"
	"time"
)

func TestSummaryRevalidatesBatchAfterReadingFirstRow(t *testing.T) {
	for _, change := range []string{"entry", "root", "cancel"} {
		t.Run(change, func(t *testing.T) {
			store := openFileStore(t)
			for _, id := range []string{"first", "last"} {
				must(t, store.SaveMetadata(id, Metadata{Tags: []string{id}}))
			}
			deadline, stop := context.WithTimeout(t.Context(), 5*time.Second)
			defer stop()
			ctx, cancel := context.WithCancel(deadline)
			defer cancel()
			store.layout.RLock()
			unlock := sync.OnceFunc(store.lockCanonical("last"))
			defer unlock()
			var rows []Summary
			var err error
			done := make(chan struct{})
			go func() {
				defer close(done)
				rows, err = store.ReadSummaries(ctx, nil)
			}()
			waitForPublicationOnCleanup(t, done)
			awaitSummaryLock(t, ctx, store, "last")
			path := pathIn(store.root, "last")
			if change == "root" {
				path = store.root
			}
			if change == "cancel" {
				cancel()
			} else {
				must(t, os.Rename(path, store.root+".saved"))
			}
			unlock()
			select {
			case <-done:
			case <-deadline.Done():
				t.Fatal(deadline.Err())
			}
			switch change {
			case "entry":
				if err != nil || len(rows) != 1 || rows[0].ID != "first" {
					t.Fatalf("unrelated row lost: %+v, %v", rows, err)
				}
			case "root":
				if err != nil || len(rows) != 0 {
					t.Fatalf("detached rows: %+v, %v", rows, err)
				}
			case "cancel":
				if !errors.Is(err, context.Canceled) || rows != nil {
					t.Fatalf("partial read: %+v, %v", rows, err)
				}
			}
			if change != "cancel" {
				must(t, os.Rename(store.root+".saved", path))
			}
			rows, err = store.ReadSummaries(deadline, nil)
			must(t, err)
			if len(rows) != 2 || rows[0].ID != "first" || rows[1].ID != "last" {
				t.Fatalf("retry: %+v", rows)
			}
		})
	}
}

func TestCatalogAndListRecoverWithoutPublishingPartialRows(t *testing.T) {
	store := openFileStore(t)
	ctx := t.Context()
	creation := &SessionCreation{CreatedAt: "2026-09-19T20:00:00"}
	must(t, store.SaveMetadata("draft", Metadata{Creation: creation}))
	name := "pinned title"
	must(t, store.SaveMetadata("named", Metadata{SessionName: &name}))
	dir := pathIn(store.root, "other")
	history := pathIn(dir, historyFile)
	meta := pathIn(dir, metadataFile)
	must(t, os.MkdirAll(meta, 0o700))
	must(t, os.Mkdir(history, 0o700))
	if rows, err := store.CatalogSummaries(ctx); rows != nil || !errors.Is(err, ErrSessionSummaryRead) || !errors.Is(err, fs.ErrInvalid) {
		t.Fatalf("catalog with unreadable metadata: %+v, %v", rows, err)
	}
	must(t, os.Remove(meta))
	must(t, store.SaveMetadata("other", Metadata{Creation: creation}))
	rows, err := store.CatalogSummaries(ctx)
	must(t, err)
	if len(rows) != 3 || rows[0].ID != "draft" || rows[2].ID != "other" ||
		rows[2].Metadata.Creation == nil || rows[2].Metadata.Creation.CreatedAt != creation.CreatedAt {
		t.Fatalf("missing creation facts: %+v", rows)
	}
	if rows, err := store.ReadSummaries(ctx, nil); rows != nil || !errors.Is(err, ErrSessionSummaryRead) {
		t.Fatalf("list with unreadable history: %+v, %v", rows, err)
	}
	must(t, os.Remove(history))
	must(t, os.Symlink("missing", history))
	rows, err = store.ReadSummaries(ctx, nil)
	must(t, err)
	if len(rows) != 1 || rows[0].ID != "named" || rows[0].Metadata.SessionName == nil || *rows[0].Metadata.SessionName != name {
		t.Fatalf("list with missing history: %+v", rows)
	}
	must(t, os.Remove(history))
	writeAt(t, history, []byte(`{"role":"user","sender":"wake","content":"automated"}`+"\n"+oldRecord+"\n"))
	rows, err = store.ReadSummaries(ctx, nil)
	must(t, err)
	if len(rows) != 2 || rows[1].ID != "other" || rows[1].FirstUserMessage == nil || *rows[1].FirstUserMessage != "confirmed" {
		t.Fatalf("repaired history: %+v", rows)
	}
}

func TestMediaRemovedBeforeWriteMustPassContentCheckAgain(t *testing.T) {
	store := openFileStore(t)
	const id = "source"
	original := []byte("abc")
	key := fmt.Sprintf("%x", sha256.Sum256(original))
	must(t, store.WriteMedia(id, key, original))
	path, err := store.MediaPath(id, key)
	must(t, err)
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	store.layout.RLock()
	unlock := sync.OnceFunc(store.lockCanonical(id))
	defer unlock()
	done := make(chan struct{})
	var writeErr error
	go func() {
		defer close(done)
		writeErr = store.WriteMedia(id, key, []byte("wrong"))
	}()
	waitForPublicationOnCleanup(t, done)
	awaitSummaryLock(t, ctx, store, id)
	must(t, os.Remove(path))
	unlock()
	select {
	case <-done:
		if writeErr == nil {
			t.Fatal("installed unverified replacement")
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	assertAbsent(t, path)
	must(t, os.Mkdir(path, 0o700))
	if err := store.WriteMedia(id, key, original); err == nil {
		t.Fatal("directory treated as stored media")
	}
	must(t, os.Remove(path))
	must(t, store.WriteMedia(id, key, original))
	assertHistoryBytes(t, path, original)
}
