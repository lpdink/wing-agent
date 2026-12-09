package session

import (
	"context"
	"encoding/json"
	"errors"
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
	t.Cleanup(func() { _ = service.Close(ctx) })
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
	if err := service.Subscribe(ctx, id, key, false, func(batch ...Event) bool {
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
	if _, err := service.Fork(ctx, id, "e1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("event target accepted: %v", err)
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
	t.Cleanup(func() { _ = service.Close(ctx) })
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
	service.Disconnect(ctx, "first")
	service.Disconnect(ctx, "second")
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
		if actual.result != (CompactResult{28, 4}) || actual.err != nil {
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

func TestDurabilityMaterializesDraftWithoutCreatingATurn(t *testing.T) {
	ctx := testContext(t)
	service, store, _ := fileService(t, ctx, Options{})
	snap, err := service.Create(ctx, CreateOptions{Override: Override{AppendSystemPrompt: ptr("retained")}})
	if err != nil {
		t.Fatal(err)
	}
	if exists, err := store.Exists(snap.ID); err != nil || exists {
		t.Fatalf("untouched draft exists: %v, %v", exists, err)
	}
	if err := service.EnsureDurable(ctx, snap.ID); err != nil {
		t.Fatal(err)
	}
	meta, err := store.LoadMetadata(snap.ID)
	if err != nil || meta == nil || value(meta.AppendSystemPrompt) != "retained" || meta.LastInteraction != nil {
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
