package session

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestCanonicalHydrationRetriesWhenAliasAppears(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	if err := os.Mkdir(filepath.Join(root, "CaseCheck"), 0o700); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(root, "casecheck")); os.IsNotExist(err) {
		t.Skip("case-sensitive filesystem")
	} else if err != nil {
		t.Fatal(err)
	}
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	const alias, canonical = "review-canonical", "Review-Canonical"
	store := &registryRaceStore{
		Backend: file, alias: alias, canonical: canonical,
		staleAlias: make(chan struct{}), resumeAlias: make(chan struct{}),
		loading: make(chan struct{}), finishLoad: make(chan struct{}), duplicateLoad: make(chan struct{}),
	}
	var resume, finish sync.Once
	defer resume.Do(func() { close(store.resumeAlias) })
	defer finish.Do(func() { close(store.finishLoad) })
	completed := make(chan Event, 2)
	config := serviceConfig(t)
	service := NewService(ctx, Options{
		File: store, Config: func() *settings.Config { return config },
		Run: func(ctx context.Context, turn *Turn) Result { return Result{Err: turn.CommitInput(ctx)} },
		OnEvent: func(event Event) {
			if event.Type == "done" {
				completed <- event
			}
		},
	})
	closeLifecycleService(t, service)
	type loaded struct {
		owner *Session
		err   error
	}
	load := func(id string) <-chan loaded {
		result := make(chan loaded, 1)
		go func() {
			owner, err := service.ensure(ctx, id)
			result <- loaded{owner, err}
		}()
		return result
	}
	awaitOwner := func(result <-chan loaded) *Session {
		t.Helper()
		select {
		case outcome := <-result:
			if outcome.err != nil {
				t.Fatal(outcome.err)
			}
			return outcome.owner
		case <-ctx.Done():
			t.Fatal(ctx.Err())
			return nil
		}
	}

	aliased := load(alias)
	waitForBarrier(t, ctx, store.staleAlias, "alias lookup did not get its absent disk view")
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(canonical)}); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Release(ctx, canonical); err != nil {
		t.Fatal(err)
	}
	store.blockLoad.Store(true)
	claimed := load(canonical)
	waitForBarrier(t, ctx, store.loading, "canonical load did not reach metadata")
	resume.Do(func() { close(store.resumeAlias) })

	// An independently published alias would reach a second metadata read
	// while the canonical holder is stopped at the first one.
	var first *Session
	select {
	case <-store.duplicateLoad:
		first = awaitOwner(aliased)
		t.Error("alias performed hydration while the canonical reservation was held")
	case <-time.After(100 * time.Millisecond):
	}
	finish.Do(func() { close(store.finishLoad) })
	if first == nil {
		first = awaitOwner(aliased)
	}
	second := awaitOwner(claimed)
	if first != second || first.id != canonical || len(service.owners()) != 1 {
		t.Errorf("alias and canonical did not join one owner: %p, %p, registry=%v", first, second, service.owners())
	}
	for index, owner := range []*Session{first, second} {
		request := []string{"from-alias", "from-canonical"}[index]
		if err := owner.Post(ctx, Input{RequestID: request, Content: request}); err != nil {
			t.Fatal(err)
		}
		select {
		case got := <-completed:
			if got.RequestID != request || got.Data.(Result).Err != nil {
				t.Fatalf("completion for %q: %+v", request, got)
			}
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		}
	}
	if _, err := service.Release(ctx, alias); err != nil {
		t.Fatal(err)
	}
	cold, err := service.Resume(ctx, alias, Override{})
	if err != nil {
		t.Fatal(err)
	}
	var inputs []string
	for _, msg := range cold.Messages {
		if msg.Role == conversation.RoleUser {
			inputs = append(inputs, msg.Text())
		}
	}
	if cold.ID != canonical || !slices.Equal(inputs, []string{"from-alias", "from-canonical"}) {
		t.Errorf("cold %q lost successful inputs: %v", cold.ID, inputs)
	}
	coldOwner := service.owner(canonical)
	if err := service.Close(ctx); err != nil {
		t.Fatal(err)
	}
	for _, owner := range []*Session{first, second, coldOwner} {
		select {
		case <-owner.done:
		default:
			t.Fatalf("close returned with a live owner %p", owner)
		}
	}
}

type registryRaceStore struct {
	Backend
	alias, canonical                   string
	staleAlias, resumeAlias            chan struct{}
	loading, finishLoad, duplicateLoad chan struct{}
	aliasLookups, loads                atomic.Int32
	blockLoad                          atomic.Bool
}

func (s *registryRaceStore) ResolveID(id string) (string, error) {
	key, err := s.Backend.ResolveID(id)
	if id == s.alias && s.aliasLookups.Add(1) == 2 {
		close(s.staleAlias)
		<-s.resumeAlias
	}
	return key, err
}

func (s *registryRaceStore) LoadMetadata(id string) (*storage.Metadata, error) {
	if id == s.canonical && s.blockLoad.Load() {
		switch s.loads.Add(1) {
		case 1:
			close(s.loading)
			<-s.finishLoad
		case 2:
			close(s.duplicateLoad)
		}
	}
	return s.Backend.LoadMetadata(id)
}

func TestSessionPublicationRequiresLiveMatchingReservation(t *testing.T) {
	ctx := testContext(t)
	service, file, _ := fileService(t, ctx, Options{})
	const id = "reserved"
	reservation, err := service.reserveKey(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := reservation.publish("different", file, nil, storage.Metadata{}, binding{}, conversation.NewChain(nil)); !errors.Is(err, errSessionKeyChanged) {
		t.Fatalf("wrong key publication: %v", err)
	}
	reservation.release()
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
		t.Fatal(err)
	}
	owner := service.owner(id)
	current, err := service.reserveKey(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	defer current.release()
	if _, err := reservation.publish(id, file, nil, storage.Metadata{}, binding{}, conversation.NewChain(nil)); !errors.Is(err, errSessionKeyChanged) {
		t.Fatalf("stale reservation published with a newer holder: %v", err)
	}
	if _, err := current.publish(id, file, nil, storage.Metadata{}, binding{}, conversation.NewChain(nil)); !errors.Is(err, ErrBusy) {
		t.Fatalf("publication over an existing owner: %v", err)
	}
	if service.owner(id) != owner || service.owner("different") != nil {
		t.Fatal("invalid publication changed the registry")
	}
}

type rejectCreationStore struct {
	Backend
	fail bool
}

func (s *rejectCreationStore) SaveMetadata(id string, meta storage.Metadata) error {
	if s.fail {
		return os.ErrPermission
	}
	return s.Backend.SaveMetadata(id, meta)
}

func TestCreateDoesNotPublishBeforeMetadataCommit(t *testing.T) {
	ctx := testContext(t)
	file, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	store := &rejectCreationStore{Backend: file, fail: true}
	config := serviceConfig(t)
	var creations []storage.Metadata
	service := NewService(ctx, Options{
		File: store, Config: func() *settings.Config { return config },
		OnCreate: func(_ string, meta storage.Metadata) { creations = append(creations, meta) },
	})
	closeLifecycleService(t, service)
	const id = "retry-create"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id), Title: ptr("Failed")}); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("create returned %v", err)
	}
	if _, err := service.ResolveSession(ctx, id); !errors.Is(err, ErrNotFound) || len(creations) != 0 {
		t.Fatalf("failed create was published: resolve=%v catalog=%+v", err, creations)
	}
	store.fail = false
	created, err := service.Create(ctx, CreateOptions{ID: ptr(id), Title: ptr("Recovered")})
	if err != nil || created.ID != id || value(created.Metadata.SessionName) != "Recovered" || len(creations) != 1 {
		t.Fatalf("retry did not create a fresh session: %+v catalog=%+v err=%v", created, creations, err)
	}
	if actual, err := file.LoadMetadata(id); err != nil || actual == nil || value(actual.SessionName) != "Recovered" {
		t.Fatalf("retried metadata = %+v, %v", actual, err)
	}
}
