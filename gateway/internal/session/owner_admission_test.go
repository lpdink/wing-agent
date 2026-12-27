package session

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"sync"
	"testing"
	"testing/synctest"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestShutdownDuringCreateKeepsOnlyCommittedBinding(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := testContext(t)
		const id = "initializing"
		store := &metadataBarrierStore{
			Backend: storage.NewMemory(), blockedID: id,
			entered: make(chan struct{}), release: make(chan struct{}),
		}
		release := sync.OnceFunc(func() { close(store.release) })
		defer release()
		opts := Options{File: store, Tools: admissionTools(t)}
		service := coverageService(t, ctx, opts)
		created := make(chan error, 1)
		go func() {
			_, err := service.Create(ctx, CreateOptions{
				ID: ptr(id), Title: ptr("first"),
				Override: Override{ModelID: ptr("model"), Tools: ptr([]string{"Read"})},
			})
			created <- err
		}()
		waitForBarrier(t, ctx, store.entered, "create did not reach metadata commit")
		waiting := make(chan error, 1)
		go func() {
			_, err := service.Resume(ctx, id, Override{Tools: ptr([]string{"Write"})})
			waiting <- err
		}()
		synctest.Wait()
		select {
		case err := <-waiting:
			t.Fatalf("resume overtook creation: %v", err)
		default:
		}
		deadline, cancel := context.WithTimeout(ctx, time.Second)
		defer cancel()
		if err := service.Close(deadline); !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("close during commit: %v", err)
		}
		if err := coverageReceive(t, ctx, waiting); !errors.Is(err, ErrClosed) {
			t.Fatalf("waiting resume: %v", err)
		}
		release()
		if err := service.Close(ctx); err != nil {
			t.Fatal(err)
		}
		if err := coverageReceive(t, ctx, created); err != nil {
			t.Fatalf("committed create: %v", err)
		}
		if service.owner(id) != nil {
			t.Fatal("closing service published a new owner")
		}
		reopened := coverageService(t, ctx, opts)
		cold, err := reopened.Resume(ctx, id, Override{})
		if err != nil || value(cold.Metadata.SessionName) != "first" || !slices.Equal(cold.Execution.Tools.Refs(), []string{"Read"}) {
			t.Fatalf("binding after shutdown: %+v, %v", cold.Metadata, err)
		}
	})
}

// Model a case-insensitive store where a racing creator wins the claim
// after the first lookup. Only the canonical path is backed by a real file.
type lateAliasStore struct {
	*storage.FileStore
	alias, canonical string
	visible          bool
}

func (s *lateAliasStore) ResolveID(id string) (string, error) {
	if id == s.alias {
		if !s.visible {
			return "", nil
		}
		id = s.canonical
	}
	return s.FileStore.ResolveID(id)
}

func (s *lateAliasStore) ClaimID(id string) (string, error) {
	if id == s.alias {
		s.visible = true
		id = s.canonical
	}
	return s.FileStore.ClaimID(id)
}

func TestLateAliasAdoptionPreservesOwnerAndRejectsPartialOverrides(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	store := &lateAliasStore{FileStore: file, alias: "project", canonical: "Project"}
	var creations []string
	service := coverageService(t, ctx, Options{
		File: store, Tools: admissionTools(t),
		OnCreate: func(id string, _ storage.Metadata) { creations = append(creations, id) },
	})
	tags := make([]string, 64)
	for i := range tags {
		tags[i] = fmt.Sprintf("tag%d", i)
	}
	workspace := t.TempDir()
	original, err := service.Create(ctx, CreateOptions{
		ID: &store.canonical, Title: ptr("original"), ParentSessionID: ptr("parent"), Workspace: &workspace, Tags: tags,
		Override: Override{Tools: ptr([]string{"Read"}), MaxTurns: ptr(3)},
	})
	if err != nil {
		t.Fatal(err)
	}
	adopt := CreateOptions{
		ID: &store.alias, Title: ptr("ignored"), ParentSessionID: ptr("ignored"), Tags: []string{"extra"},
		Override: Override{Tools: ptr([]string{"Write"}), MaxTurns: ptr(1), Effort: ptr("low")},
	}
	if _, err := service.Create(ctx, adopt); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("tag overflow on adoption: %v", err)
	}
	unchanged, err := service.Get(ctx, store.alias)
	if err != nil || unchanged.ID != store.canonical ||
		!slices.Equal(unchanged.Execution.Tools.Refs(), []string{"Read"}) || unchanged.Execution.Effort != nil ||
		!slices.Equal(unchanged.Metadata.Tags, tags) {
		t.Fatalf("partially adopted: %+v, %v", unchanged.Metadata, err)
	}
	if _, err := service.Tags(ctx, store.alias, nil, tags[:1]); err != nil {
		t.Fatal(err)
	}
	adopted, err := service.Create(ctx, adopt)
	if err != nil || adopted.ID != store.canonical || !slices.Equal(creations, []string{store.canonical}) ||
		value(adopted.Metadata.ParentSessionID) != "parent" || value(adopted.Metadata.SessionName) != "original" {
		t.Fatalf("owner after retry: %+v, creations=%v err=%v", adopted.Metadata, creations, err)
	}
	if value(adopted.Execution.MaxTurns) != 3 || value(adopted.Execution.Effort) != "low" ||
		!slices.Equal(adopted.Execution.Tools.Refs(), []string{"Write"}) {
		t.Fatalf("retry binding: %+v", adopted.Metadata)
	}
	if !slices.Equal(adopted.Metadata.Tags, slices.Concat(tags[1:], adopt.Tags)) ||
		adopted.Metadata.TagMeta["extra"].AddedAt == nil ||
		value(adopted.Metadata.TagMeta[tags[1]].AddedAt) != value(original.Metadata.TagMeta[tags[1]].AddedAt) {
		t.Fatalf("retry tags: %+v", adopted.Metadata.TagMeta)
	}
	if got, err := service.ReadWorkspace(ctx, store.alias); err != nil || value(got) != workspace {
		t.Fatalf("workspace=%v err=%v", got, err)
	}
	if _, err := service.Release(ctx, store.alias); err != nil {
		t.Fatal(err)
	}
	if _, err := service.UploadFile(ctx, store.alias, "../outside", []byte("invalid")); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("invalid upload: %v", err)
	}
	ref, err := service.UploadFile(ctx, store.alias, "proof.txt", []byte("canonical"))
	if err != nil {
		t.Fatal(err)
	}
	relative, err := filepath.Rel(filepath.Join(root, store.canonical), ref.Path)
	if err != nil || !filepath.IsLocal(relative) {
		t.Fatalf("upload outside canonical session: %q, %v", ref.Path, err)
	}
	if data, err := os.ReadFile(ref.Path); err != nil || string(data) != "canonical" {
		t.Fatalf("aliased upload: %+v %q %v", ref, data, err)
	}
	if _, err := service.Status(ctx, store.canonical); !errors.Is(err, ErrNotFound) {
		t.Fatalf("upload hydrated session: %v", err)
	}
	cold, err := service.Resume(ctx, store.canonical, Override{})
	if err != nil || !slices.Equal(cold.Execution.Tools.Refs(), []string{"Write"}) ||
		!slices.Equal(cold.Metadata.Tags, adopted.Metadata.Tags) {
		t.Fatalf("cold retry: %+v, %v", cold.Metadata, err)
	}
}
