package session

import (
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"sync"
	"sync/atomic"

	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func fileService(t *testing.T, ctx context.Context, options Options) (*Service, *storage.FileStore, string) {
	t.Helper()
	root := t.TempDir()
	store, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	config := serviceConfig(t)
	options.File = store
	if options.Config == nil {
		options.Config = func() *settings.Config { return config }
	}
	if options.Run == nil {
		options.Run = func(ctx context.Context, turn *Turn) Result { return Result{Err: turn.CommitInput(ctx)} }
	}
	service := NewService(ctx, options)
	closeLifecycleService(t, service)
	return service, store, root
}

func seedHistory(t *testing.T, root, id, metadata string, records ...string) {
	t.Helper()
	dir := filepath.Join(root, id)
	if err := os.Mkdir(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "metadata.json"), []byte(metadata), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "history.jsonl"), []byte(strings.Join(records, "\n")+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
}

func serviceWatcher(t *testing.T, ctx context.Context, service *Service, id, key string) chan Event {
	t.Helper()
	events := make(chan Event, 50)
	if err := service.Subscribe(ctx, ctx, id, key, false, nil, func(batch ...Event) bool {
		for _, event := range batch {
			select {
			case events <- event:
			default:
				return false
			}
		}
		return true
	}); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, ctx, events, "session_init")
	nextEvent(t, ctx, events, "context_stats")
	return events
}

func awaitEvent(t *testing.T, ctx context.Context, events <-chan Event, kind string) Event {
	t.Helper()
	for {
		select {
		case event := <-events:
			if event.Type == kind {
				return event
			}
		case <-ctx.Done():
			t.Fatalf("waiting for %s: %v", kind, ctx.Err())
			return Event{}
		}
	}
}

func TestRawLifecycleBranchesTagsAndArchive(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "Raw-Session"
	seedHistory(t, root, id, `{"session_name":"raw seed","parent_session_id":"parent","append_system_prompt":"  retained\n"}`,
		`{"uuid":"u1","role":"user","content":"first","origin_session_id":"peer"}`,
		`{"uuid":"a1","parent_uuid":"u1","role":"assistant","content_blocks":[{"type":"thinking","thinking":"thinking","signature":"proof"},{"type":"text","text":"answer"}]}`,
		`{"uuid":"e1","parent_uuid":"a1","role":"event","type":"turn_result","duration_ms":100}`,
		`{"uuid":"u2","parent_uuid":"e1","role":"user","content":"draft two"}`,
	)
	firstTag, err := service.Tags(ctx, id, []string{"pin", "lane"}, []string{"lane"})
	if err != nil || !slices.Equal(firstTag.Tags, []string{"pin"}) || !slices.Equal(firstTag.Added, []string{"pin"}) {
		t.Fatalf("cold tag mutation: %+v, %v", firstTag, err)
	}
	rows, err := service.List(ctx, ListFilter{Statuses: []string{"inactive"}, Tags: []string{"pin"}, Parent: ptr("parent")})
	if err != nil || len(rows) != 1 || rows[0].ID != id {
		t.Fatalf("cold listing: %+v, %v", rows, err)
	}
	before, err := service.Resume(ctx, id, Override{AppendSystemPrompt: ptr("ignored")})
	if err != nil || len(before.Replay) != 3 || before.Replay[1].Reasoning != "thinking" || before.Replay[1].TurnResult.DurationMS != 100 {
		t.Fatalf("raw resume: %+v, %v", before.Replay, err)
	}
	fork, err := service.Fork(ctx, id, "u2")
	if err != nil || fork.Draft != "draft two" || len(fork.Session.Replay) != 2 {
		t.Fatalf("fork: %+v, %v", fork, err)
	}
	if fork.Session.Messages[0].UUID == "u1" || fork.Session.Messages[1].ParentUUID != fork.Session.Messages[0].UUID ||
		fork.Session.Messages[0].OriginSessionID != "peer" || value(fork.Session.Metadata.ForkedFrom) != id || fork.Session.Metadata.ParentSessionID != nil ||
		fork.Session.Execution.System.Append != "  retained\n" {
		t.Fatalf("forked precedence or bindings differ: %+v", fork.Session)
	}
	for _, target := range []string{"e1", "unknown"} {
		_, err := service.Fork(ctx, id, target)
		if _, ok := errors.AsType[*conversation.BranchTargetNotFoundError](err); !ok || errors.Is(err, ErrNotFound) {
			t.Fatalf("fork target %q: %v", target, err)
		}
	}
	draft, err := service.Rewind(ctx, id, "u2")
	if err != nil || value(draft) != "draft two" {
		t.Fatalf("rewind: %v, %v", draft, err)
	}
	after, err := service.Get(ctx, id)
	if err != nil || len(after.Replay) != 2 || after.Messages[1].UUID == "a1" || after.Messages[1].UsageBoundaryUUID != after.Messages[1].UUID {
		t.Fatalf("rewound history: %+v, %v", after.Messages, err)
	}
	released, err := service.Release(ctx, id)
	if err != nil || !released.Released {
		t.Fatalf("release: %+v, %v", released, err)
	}
	out, err := service.Archive(ctx, id, true)
	if err != nil || !out.Archived || !out.Changed {
		t.Fatalf("archive: %+v, %v", out, err)
	}
	if _, err := service.Resume(ctx, id, Override{}); !errors.Is(err, ErrArchived) {
		t.Fatalf("archived resume: %v", err)
	}
	out, err = service.Archive(ctx, id, false)
	if err != nil || out.Archived || !out.Changed {
		t.Fatalf("restore: %+v, %v", out, err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || !reflect.DeepEqual(cold.Replay, after.Replay) || cold.Metadata.LastInteraction == nil {
		t.Fatalf("restored history: %+v, %v", cold.Replay, err)
	}
}

func TestConcurrentCanonicalResumeHasOneOwner(t *testing.T) {
	ctx := testContext(t)
	service, store, root := fileService(t, ctx, Options{})
	const id = "Canonical-Owner"
	seedHistory(t, root, id, `{"session_name":"claim"}`, `{"uuid":"u1","role":"user","content":"seed"}`)
	alias, err := store.ResolveID(strings.ToLower(id))
	if err != nil {
		t.Fatal(err)
	}
	requests := make(chan string, 16)
	results := make(chan *Session, cap(requests))
	var wg sync.WaitGroup
	for range cap(requests) {
		wg.Go(func() {
			requested := <-requests
			owner, err := service.ensure(ctx, requested)
			if err != nil {
				t.Error(err)
			}
			results <- owner
		})
	}
	for i := range cap(requests) {
		requested := id
		if alias != "" && i%2 == 1 {
			requested = strings.ToLower(id)
		}
		requests <- requested
	}
	wg.Wait()
	close(results)
	owner := <-results
	for next := range results {
		if owner == nil || next != owner || next.id != id {
			t.Fatalf("multiple owners for canonical ID: %p and %p", owner, next)
		}
	}
}

type faultStore struct {
	Backend
	enabled atomic.Bool
}

func (store *faultStore) OpenLog(id string) (storage.MessageLog, error) {
	log, err := store.Backend.OpenLog(id)
	if err != nil {
		return nil, err
	}
	return faultLog{log, &store.enabled}, nil
}

type faultLog struct {
	storage.MessageLog
	enabled *atomic.Bool
}

func (l faultLog) AppendBatch(records []json.RawMessage) (storage.WriteResult, error) {
	if l.enabled.Load() {
		return storage.Indeterminate, errors.New("test sync and rollback failure")
	}
	return l.MessageLog.AppendBatch(records)
}

func TestUncertainServiceAppendRefreshesBothSubscribersAndCanResume(t *testing.T) {
	ctx := testContext(t)
	base, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	store := &faultStore{Backend: base}
	config := serviceConfig(t)
	service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }, Run: func(ctx context.Context, turn *Turn) Result {
		return Result{Err: turn.CommitInput(ctx)}
	}})
	closeLifecycleService(t, service)
	const id = "disk-failure"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
		t.Fatal(err)
	}
	first := serviceWatcher(t, ctx, service, id, "first")
	second := serviceWatcher(t, ctx, service, id, "second")
	if err := service.Post(ctx, id, Input{RequestID: "confirmed", Content: "confirmed"}); err != nil {
		t.Fatal(err)
	}
	for _, events := range []chan Event{first, second} {
		awaitEvent(t, ctx, events, "done")
	}
	confirmed, err := service.Get(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	store.enabled.Store(true)
	if err := service.Post(ctx, id, Input{RequestID: "unknown", Content: "unknown"}); err != nil {
		t.Fatal(err)
	}
	for _, events := range []chan Event{first, second} {
		for _, kind := range []string{"delivered", "user_message_queued", "turn_result", "error", "done"} {
			nextEvent(t, ctx, events, kind)
		}
		snap := nextEvent(t, ctx, events, "session_history_refreshed").Data.(Snapshot)
		if snap.Status != "idle" || len(snap.Pending) != 0 || !reflect.DeepEqual(snap.Replay, confirmed.Replay) {
			t.Fatalf("ambiguous outcome claimed a history change: %+v", snap)
		}
	}
	service.Unsubscribe(ctx, id, "first")
	service.Unsubscribe(ctx, id, "second")
	if released, err := service.Release(ctx, id); err != nil || !released.Released {
		t.Fatalf("release: %+v, %v", released, err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || !reflect.DeepEqual(cold.Replay, confirmed.Replay) {
		t.Fatalf("rehydrated uncertain history: %+v, %v", cold.Replay, err)
	}
	store.enabled.Store(false)
	events := serviceWatcher(t, ctx, service, id, "retry")
	if err := service.Post(ctx, id, Input{RequestID: "retry", Content: "recovered"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "done")
	got, err := service.Get(ctx, id)
	if err != nil || len(got.Messages) != 2 || got.Messages[1].Text() != "recovered" {
		t.Fatalf("continued result: %+v, %v", got.Messages, err)
	}
}

func TestManualCompactQueuesInputAndRejectsRewind(t *testing.T) {
	ctx := testContext(t)
	started := make(chan CompactRequest, 1)
	finish := make(chan struct{})
	service, _, root := fileService(t, ctx, Options{Summarize: func(ctx context.Context, request CompactRequest) (Summary, error) {
		started <- request
		select {
		case <-finish:
			return Summary{Text: "<summary>compacted</summary>", Usage: conversation.Usage{PromptTokens: 28, CompletionTokens: 4}}, nil
		case <-ctx.Done():
			return Summary{}, ctx.Err()
		}
	}})
	const id = "compact-lock"
	seedHistory(t, root, id, `{"session_name":"compact"}`, `{"uuid":"u1","role":"user","content":"original"}`)
	events := serviceWatcher(t, ctx, service, id, "one")
	outcome := make(chan compactOutcome, 1)
	go func() {
		result, err := service.Compact(ctx, id, "preserve details")
		outcome <- compactOutcome{result, err}
	}()
	select {
	case request := <-started:
		if request.Instruction != "preserve details" || request.Mode != "manual" {
			t.Fatalf("wrong compaction request: %+v", request)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	if _, err := service.Rewind(ctx, id, "current"); !errors.Is(err, ErrBusy) {
		t.Fatalf("rewind against active compaction: %v", err)
	}
	if _, err := service.Fork(ctx, id, "u1"); !errors.Is(err, ErrBusy) {
		t.Fatalf("targeted fork against active compaction: %v", err)
	}
	if fork, err := service.Fork(ctx, id, "current"); err != nil || len(fork.Session.Messages) != 1 || fork.Session.Messages[0].Text() != "original" {
		t.Fatalf("current fork during compaction: %+v, %v", fork.Session.Messages, err)
	}
	if err := service.Post(ctx, id, Input{RequestID: "after", Content: "after compact"}); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, ctx, events, "delivered")
	nextEvent(t, ctx, events, "user_message_queued")
	snap, err := service.Get(ctx, id)
	if err != nil || len(snap.Pending) != 1 || len(snap.Messages) != 1 {
		t.Fatalf("compact admission: %+v, %v", snap, err)
	}
	close(finish)
	select {
	case actual := <-outcome:
		if actual.result != (CompactResult{"28", "4"}) || actual.err != nil {
			t.Fatalf("compact result: %+v", actual)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	nextEvent(t, ctx, events, "compact_done")
	awaitEvent(t, ctx, events, "turn_started")
	awaitEvent(t, ctx, events, "done")
	snap, err = service.Get(ctx, id)
	if err != nil || len(snap.Messages) != 2 || !strings.HasPrefix(snap.Messages[0].Text(), "[Compact] compacted") || snap.Messages[1].Text() != "after compact" {
		t.Fatalf("after compact: %+v, %v", snap.Messages, err)
	}
}

func TestStalledInterruptRetainsOwnerUntilWorkerReturns(t *testing.T) {
	ctx := testContext(t)
	entered := make(chan struct{})
	lateExit := make(chan struct{})
	service, _, _ := fileService(t, ctx, Options{InterruptWait: 10 * time.Millisecond, Run: func(ctx context.Context, turn *Turn) Result {
		if turn.RequestID == "slow" {
			close(entered)
			<-lateExit
			return Result{Err: ctx.Err()}
		}
		return Result{Err: turn.CommitInput(ctx)}
	}})
	const id = "busy"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
		t.Fatal(err)
	}
	events := serviceWatcher(t, ctx, service, id, "one")
	if err := service.Post(ctx, id, Input{RequestID: "slow", Content: "slow"}); err != nil {
		t.Fatal(err)
	}
	<-entered
	if err := service.Interrupt(ctx, id); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "notice")
	awaitEvent(t, ctx, events, "interrupted")
	if err := service.Post(ctx, id, Input{RequestID: "successor", Content: "successor"}); err != nil {
		t.Fatal(err)
	}
	snap, err := service.Get(ctx, id)
	if err != nil || snap.Status != "working" || len(snap.Pending) != 2 || len(snap.Messages) != 0 {
		t.Fatalf("stalled worker was replaced early: %+v, %v", snap, err)
	}
	close(lateExit)
	awaitEvent(t, ctx, events, "done")
	snap, err = service.Get(ctx, id)
	if err != nil || len(snap.Messages) != 1 || snap.Messages[0].Text() != "successor" {
		t.Fatalf("late exit blocked the successor: %+v, %v", snap, err)
	}
}

func TestCreationPersistsWithoutStartingATurn(t *testing.T) {
	ctx := testContext(t)
	service, store, _ := fileService(t, ctx, Options{})
	snap, err := service.Create(ctx, CreateOptions{Override: Override{AppendSystemPrompt: ptr("retained")}})
	if err != nil {
		t.Fatal(err)
	}
	if exists, err := store.Exists(snap.ID); err != nil || !exists {
		t.Fatalf("empty session existence: %v, %v", exists, err)
	}
	meta, err := store.LoadMetadata(snap.ID)
	if err != nil || meta == nil || value(meta.AppendSystemPrompt) != "retained" || meta.LastInteraction != nil || meta.Creation == nil {
		t.Fatalf("durable draft has non-draft state: %+v, %v", meta, err)
	}
	if _, err := service.Release(ctx, snap.ID); err != nil {
		t.Fatal(err)
	}
	cold, err := service.Resume(ctx, snap.ID, Override{})
	if err != nil || len(cold.Messages) != 0 || cold.Execution.System.Append != "retained" {
		t.Fatalf("cold draft: %+v, %v", cold, err)
	}
}

type compactBarrierStore struct {
	Backend
	entered chan struct{}
	proceed chan struct{}
}

func (store compactBarrierStore) OpenLog(id string) (storage.MessageLog, error) {
	log, err := store.Backend.OpenLog(id)
	if err != nil {
		return nil, err
	}
	return compactBarrierLog{log, store.entered, store.proceed}, nil
}

type compactBarrierLog struct {
	storage.MessageLog
	entered chan struct{}
	proceed chan struct{}
}

func (log compactBarrierLog) AppendBatch(records []json.RawMessage) (storage.WriteResult, error) {
	if len(records) > 1 && strings.Contains(string(records[0]), "[Compact] seeded") {
		close(log.entered)
		<-log.proceed
	}
	return log.MessageLog.AppendBatch(records)
}

func TestAutomaticCompactRefreshPreservesPendingInputForExistingSubscriber(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	const id = "compact-refresh"
	seedHistory(t, root, id, `{"session_name":"seed"}`, `{"uuid":"u1","role":"user","content":"seeded history"}`)
	log, err := file.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	if err := log.WriteAux(conversation.PendingCompactKey, json.RawMessage(`{"compact_content":"[Compact] seeded","start_uuid":"u1","end_uuid":"u1"}`)); err != nil {
		t.Fatal(err)
	}
	log.Seal()
	store := compactBarrierStore{file, make(chan struct{}), make(chan struct{})}
	var release sync.Once
	defer release.Do(func() { close(store.proceed) })
	config := serviceConfig(t)
	service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }, Run: func(ctx context.Context, turn *Turn) Result {
		return Result{Err: turn.CommitInput(ctx)}
	}})
	closeLifecycleService(t, service)
	watch := serviceWatcher(t, ctx, service, id, "already-subscribed")
	owner, err := service.hot(id)
	if err != nil {
		t.Fatal(err)
	}
	if err := change(ctx, owner, func(st *state) error {
		st.managed.binding.limits = &conversation.CompactLimits{WindowTokens: 20, KeepRecentTokens: 4}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	if err := service.Post(ctx, id, Input{RequestID: "swap", Content: strings.Repeat("input ", 20)}); err != nil {
		t.Fatal(err)
	}
	select {
	case <-store.entered:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	if err := service.Post(ctx, id, Input{RequestID: "pending", Content: "queued during append"}); err != nil {
		t.Fatal(err)
	}
	release.Do(func() { close(store.proceed) })
	committed := awaitEvent(t, ctx, watch, "user_message_committed").Data.(InputCommit)
	event := nextEvent(t, ctx, watch, "user_message_accepted")
	if !event.WillRunAgain {
		t.Fatal("accepted compacted input did not retain the active turn")
	}
	refreshEvent := nextEvent(t, ctx, watch, "session_history_refreshed")
	refresh := refreshEvent.Data.(Snapshot)
	var started string
	if err := json.Unmarshal(refreshEvent.Wire()["turn_started_at"], &started); err != nil || !strings.HasSuffix(started, "+00:00") {
		t.Fatalf("working refresh is missing the UTC turn time: %q, %v", started, err)
	}
	if len(refresh.Replay) != 2 || value(refresh.Replay[1].UUID) != committed.Message.UUID ||
		len(refresh.Pending) != 1 || refresh.Pending[0].RequestID != "pending" {
		t.Fatalf("old subscriber cannot reconcile refreshed input: %+v, %+v", committed, refresh)
	}
	next := awaitEvent(t, ctx, watch, "user_message_committed").Data.(InputCommit)
	if !slices.Equal(next.RequestIDs, []string{"pending"}) {
		t.Fatalf("queued request lost its correlation: %+v", next)
	}
	awaitEvent(t, ctx, watch, "done")
}

func closeLifecycleService(t *testing.T, service *Service) {
	t.Helper()
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := service.Close(ctx); err != nil {
			t.Error(err)
		}
	})
}

func TestArchiveCallbacksResolveCanonicalAliasAndCannotBeOvertakenByRestore(t *testing.T) {
	ctx := testContext(t)
	const id = "Archive-Alias"
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	seedHistory(t, root, id, `{"session_name":"archive alias"}`, `{"uuid":"first","role":"user","content":"seed"}`)
	alias := strings.ToLower(id)
	if resolved, err := file.ResolveID(alias); err != nil || resolved != id {
		alias = id
	}
	callback := make(chan error, 1)
	observed := make(chan bool, 2)
	proceed := make(chan struct{})
	var release sync.Once
	defer release.Do(func() { close(proceed) })
	var service *Service
	config := serviceConfig(t)
	service = NewService(ctx, Options{
		File: file, Config: func() *settings.Config { return config },
		OnArchive: func(canonical string, _ bool) {
			if canonical != id {
				t.Errorf("callback key = %q, want %q", canonical, id)
			}
			_, err := service.ResolveSession(ctx, alias)
			callback <- err
			<-proceed
		},
		OnArchiveChanged: func() {
			_, err := service.ResolveSession(ctx, alias)
			observed <- errors.Is(err, ErrArchived)
		},
	})
	old, err := service.ensure(ctx, alias)
	if err != nil {
		t.Fatal(err)
	}
	archived, restored := make(chan error, 1), make(chan error, 1)
	go func() {
		result, err := service.Archive(ctx, alias, true)
		if err == nil && (!result.Changed || !result.Archived) {
			err = errors.New("archive did not report the move")
		}
		archived <- err
	}()
	select {
	case err := <-callback:
		if !errors.Is(err, ErrArchived) {
			t.Fatalf("callback ran before durable archive: %v", err)
		}
	case <-ctx.Done():
		t.Fatal("archive callback could not reenter session resolution")
	}
	closeLifecycleService(t, service)
	go func() {
		result, err := service.Archive(ctx, alias, false)
		if err == nil && (!result.Changed || result.Archived) {
			err = errors.New("restore did not report the move")
		}
		restored <- err
	}()
	release.Do(func() { close(proceed) })
	for _, outcome := range []chan error{archived, restored} {
		select {
		case err := <-outcome:
			if err != nil {
				t.Fatal(err)
			}
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		}
	}
	if first, second := <-observed, <-observed; !first || second {
		t.Fatalf("archive notifications out of order: %t, %t", first, second)
	}
	current, err := service.ensure(ctx, alias)
	if err != nil || current == old || current.id != id {
		t.Fatalf("restored key has stale owner: old=%p current=%p error=%v", old, current, err)
	}
	if _, err := old.Snapshot(ctx); !errors.Is(err, ErrClosed) {
		t.Fatalf("old alias owner remains available after restore: %v", err)
	}
}

func TestSnapshotTagsStayAnArrayWhileEmptyMetadataIsSparse(t *testing.T) {
	ctx := testContext(t)
	service, store, _ := fileService(t, ctx, Options{})
	snap, err := service.Create(ctx, CreateOptions{})
	if err != nil {
		t.Fatal(err)
	}
	meta, err := store.LoadMetadata(snap.ID)
	if err != nil || meta == nil || meta.Tags != nil {
		t.Fatalf("persisted optional tags = %+v, err = %v", meta, err)
	}
	projected, err := json.Marshal(snap.Metadata.Tags)
	if err != nil || string(projected) != "[]" {
		t.Fatalf("snapshot tags = %s, err = %v", projected, err)
	}
}

func TestGeneratedSessionKeepsCanonicalWriterAfterExplicitAliasCreate(t *testing.T) {
	ctx := testContext(t)
	service, store, _ := fileService(t, ctx, Options{})
	var draft Snapshot
	for range 5 {
		created, err := service.Create(ctx, CreateOptions{})
		if err != nil {
			t.Fatal(err)
		}
		draft = created
		if strings.ToUpper(draft.ID) != draft.ID {
			break
		}
	}
	alias := strings.ToUpper(draft.ID)
	if alias == draft.ID {
		t.Skip("generated IDs have no case variants")
	}
	watch := serviceWatcher(t, ctx, service, draft.ID, "original")
	adopted, err := service.Create(ctx, CreateOptions{ID: &alias})
	if err != nil {
		t.Fatal(err)
	}
	actual, err := store.ResolveID(alias)
	if err != nil {
		t.Fatal(err)
	}
	if err := service.Post(ctx, draft.ID, Input{RequestID: "draft", Content: "draft turn"}); err != nil {
		t.Fatal(err)
	}
	if event := awaitEvent(t, ctx, watch, "done"); event.SessionID != draft.ID {
		t.Fatalf("original subscription lost its session correlation: %+v", event)
	}
	if actual != adopted.ID {
		t.Fatalf("response ID %q differs from disk ID %q", adopted.ID, actual)
	}
	if actual == alias {
		separate, err := service.Get(ctx, alias)
		if err != nil || len(separate.Messages) != 0 {
			t.Fatalf("distinct disk keys share history: %+v, %v", separate.Messages, err)
		}
		return
	}
	snap, err := service.Get(ctx, alias)
	if err != nil || len(snap.Messages) != 1 || snap.Messages[0].Text() != "draft turn" {
		t.Fatalf("canonical owner did not receive draft input: %+v, %v", snap.Messages, err)
	}
	aliasWatch := serviceWatcher(t, ctx, service, alias, "alias")
	if err := service.Post(ctx, alias, Input{RequestID: "alias", Content: "alias turn"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, aliasWatch, "done")
	service.Unsubscribe(ctx, alias, "alias")
	service.Unsubscribe(ctx, draft.ID, "original")
	if _, err := service.Release(ctx, alias); err != nil {
		t.Fatal(err)
	}
	snap, err = service.Resume(ctx, alias, Override{})
	if err != nil || len(snap.Messages) != 2 || snap.Messages[1].Text() != "alias turn" {
		t.Fatalf("cold canonical chain: %+v, %v", snap.Messages, err)
	}
}

func TestSymlinkLoopRejectsCreationAndPreservesPath(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "loop-key"
	path := filepath.Join(root, id)
	if err := os.Symlink(id, path); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); !errors.Is(err, fs.ErrExist) {
		t.Fatalf("creation did not report the occupied directory entry: %v", err)
	}
	if err := service.Post(ctx, id, Input{RequestID: "rejected", Content: "do not write"}); !errors.Is(err, ErrNotFound) {
		t.Fatalf("failed creation admitted input: %v", err)
	}
	if target, err := os.Readlink(path); err != nil || target != id {
		t.Fatalf("session storage replaced the original symlink: %q, %v", target, err)
	}
	if _, err := service.Get(ctx, id); !errors.Is(err, ErrNotFound) {
		t.Fatalf("rejected create published an owner: %v", err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
		t.Fatalf("cannot create on the repaired path: %v", err)
	}
}

func TestToolYoloIsRuntimeOnlyUntilAnExplicitSessionUpdate(t *testing.T) {
	ctx := testContext(t)
	service, store, _ := fileService(t, ctx, Options{Run: func(ctx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(ctx); err != nil {
			return Result{Err: err}
		}
		return Result{Err: turn.SetYolo(ctx, true)}
	}})
	const id = "tool-permission"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
		t.Fatal(err)
	}
	events := serviceWatcher(t, ctx, service, id, "watcher")
	if err := service.Post(ctx, id, Input{RequestID: "request", Content: "run Bash"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "done")
	meta, err := store.LoadMetadata(id)
	if err != nil || meta == nil || meta.Yolo != nil {
		t.Fatalf("tool permission persisted: %+v, %v", meta, err)
	}
	snapshot, err := service.Update(ctx, id, UpdateOptions{Title: ptr("renamed")})
	if err != nil || !snapshot.Execution.Yolo || snapshot.Metadata.Yolo != nil {
		t.Fatalf("unrelated update reset or persisted runtime permission: %+v, %v", snapshot, err)
	}
	snapshot, err = service.Update(ctx, id, UpdateOptions{Yolo: ptr(false)})
	if err != nil || snapshot.Execution.Yolo {
		t.Fatalf("explicit permission did not take effect: %+v, %v", snapshot, err)
	}
	meta, err = store.LoadMetadata(id)
	if err != nil || meta == nil || meta.Yolo == nil || *meta.Yolo {
		t.Fatalf("explicit permission was not persisted: %+v, %v", meta, err)
	}
}

func TestCompactOutlierSurvivesAColdSessionReplay(t *testing.T) {
	ctx := testContext(t)
	exact := "1" + strings.Repeat("0", 309)
	var usage conversation.Usage
	usage.SetTokenCounts(json.Number(exact), "7", "0")
	service, _, root := fileService(t, ctx, Options{Summarize: func(context.Context, CompactRequest) (Summary, error) {
		return Summary{Text: "<summary>compact</summary>", Usage: usage}, nil
	}})
	const id = "exact-compact"
	seedHistory(t, root, id, `{"session_name":"seed"}`, `{"uuid":"u1","role":"user","content":"first"}`)
	watch := serviceWatcher(t, ctx, service, id, "watch")
	result, err := service.Compact(ctx, id, "")
	if err != nil || result.OriginalTokens != json.Number(exact) || result.CompressedTokens != "7" {
		t.Fatalf("compaction receipt = %+v, %v", result, err)
	}
	live := awaitEvent(t, ctx, watch, "compact_done").Wire()
	service.Unsubscribe(ctx, id, "watch")
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || len(cold.Events) != 1 || !reflect.DeepEqual(live, cold.Events[0]) {
		t.Fatalf("cold compaction event differs: %+v, %v", cold.Events, err)
	}
	if cold.Metadata.Usage.LLMCalls != 0 || cold.Metadata.Usage.PromptTokens != 0 {
		t.Fatalf("compaction entered the turn usage ledger: %+v", cold.Metadata.Usage)
	}
}

func TestArchiveBlockedByRecoveryReportsOnce(t *testing.T) {
	ctx := testContext(t)
	var kinds []string
	report := func(component, kind string) { kinds = append(kinds, component+"/"+kind) }
	service, store, root := fileService(t, ctx, Options{OnArchiveRecovery: func() { report("store", "write_uncertain") }})
	store.ObserveErrors(func(kind string) { report("store", kind) })
	for _, tc := range []struct {
		id, metadata, intent, data string
		want                       error
	}{
		{"pending", `{"session_name":"pending"}`, ".wing-history-append", `{"previous_size":0}`, ErrBusy},
		{"listed", `{"session_name":"listed"}`, ".wing-binding-intent", `{`, ErrBusy},
		{"untitled", `{}`, ".wing-binding-intent", `{`, storage.ErrInvalidRecord},
		{"missing-meta", ``, ".wing-binding-intent", `{`, storage.ErrInvalidRecord},
	} {
		t.Run(tc.id, func(t *testing.T) {
			kinds = nil
			seedHistory(t, root, tc.id, tc.metadata, `{"uuid":"first","role":"user","content":"seed"}`)
			if tc.metadata == "" {
				if err := os.Remove(filepath.Join(root, tc.id, "metadata.json")); err != nil {
					t.Fatal(err)
				}
			}
			if err := os.WriteFile(filepath.Join(root, tc.id, tc.intent), []byte(tc.data), 0o600); err != nil {
				t.Fatal(err)
			}
			if _, err := store.RequiresRecovery(tc.id); len(kinds) != 0 {
				t.Fatalf("query counted %v: %v", err, kinds)
			}
			if result, err := service.Archive(ctx, tc.id, true); result.Changed || !errors.Is(err, tc.want) {
				t.Fatalf("blocked archive: %+v %v", result, err)
			}
			if !slices.Equal(kinds, []string{"store/write_uncertain"}) {
				t.Fatal(kinds)
			}
		})
	}
}

func TestForkInheritsExactTurnLimit(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	seedHistory(t, root, "source", `{"max_turns":92233720368547758081}`, `{"uuid":"u","role":"user","content":"first"}`, `{"uuid":"a","parent_uuid":"u","role":"assistant","content_blocks":[{"type":"text","text":"answer"}]}`)
	if _, err := service.Resume(ctx, "source", Override{}); err != nil {
		t.Fatal(err)
	}
	fork, err := service.Fork(ctx, "source", "a")
	if err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"source", fork.Session.ID} {
		raw, err := os.ReadFile(filepath.Join(root, id, "metadata.json"))
		if err != nil {
			t.Fatal(err)
		}
		var fields map[string]json.RawMessage
		if err := json.Unmarshal(raw, &fields); err != nil || string(fields["max_turns"]) != "92233720368547758081" {
			t.Fatalf("%s: %s %v", id, raw, err)
		}
	}
}
