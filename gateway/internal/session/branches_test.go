package session

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

const forkTestParent = "fork-parent"

var errForkMetadataTest = errors.New("injected child metadata failure")

type forkTestStore struct {
	*storage.FileStore
	stage func(context.Context, storage.ForkContent) (storage.ForkStage, error)
}

func (s *forkTestStore) StageFork(ctx context.Context, content storage.ForkContent) (storage.ForkStage, error) {
	return s.stage(ctx, content)
}

// SaveMetadata injects the corresponding fault when this test is run against
// the historical implementation, which writes directly to the live store.
func (s *forkTestStore) SaveMetadata(id string, metadata storage.Metadata) error {
	if metadata.ForkedFrom != nil {
		return errForkMetadataTest
	}
	return s.FileStore.SaveMetadata(id, metadata)
}

func TestForkMetadataFailureDoesNotPublishChild(t *testing.T) {
	ctx, service, store, root := forkTestService(t, Options{})
	store.stage = func(_ context.Context, content storage.ForkContent) (storage.ForkStage, error) {
		if value(content.Metadata.ForkedFrom) != forkTestParent || len(content.Records) == 0 {
			t.Fatalf("incomplete fork staging input: %+v", content)
		}
		return nil, errForkMetadataTest
	}
	if _, err := service.Fork(ctx, forkTestParent, "current"); !errors.Is(err, errForkMetadataTest) {
		t.Fatalf("fork failure: %v", err)
	}
	rows, err := service.List(ctx, ListFilter{})
	if err != nil {
		t.Fatal(err)
	}
	for _, row := range rows {
		if row.ID != forkTestParent {
			_, resumeErr := service.Resume(ctx, row.ID, Override{})
			t.Fatalf("failed fork is listed as %s (%s), resume error: %v", row.ID, row.Status, resumeErr)
		}
	}
	if len(rows) != 1 {
		t.Fatalf("list after failed fork: %+v", rows)
	}
	if entries, err := os.ReadDir(root); err != nil || len(entries) != 1 {
		t.Fatalf("paths after failed fork: %v, %v", entries, err)
	}
	store.stage = store.FileStore.StageFork
	branch, err := service.Fork(ctx, forkTestParent, "current")
	if err != nil || value(branch.Session.Metadata.ForkedFrom) != forkTestParent || len(branch.Session.Messages) != 1 {
		t.Fatalf("retry fork: %+v, %v", branch, err)
	}
}

func TestMemoryForkWithLoopingFileRoot(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	source, err := service.Create(ctx, CreateOptions{Backend: ptr("memory")})
	if err != nil {
		t.Fatal(err)
	}
	events := serviceWatcher(t, ctx, service, source.ID, "memory-source")
	if err := service.Post(ctx, source.ID, Input{RequestID: "seed", Content: "memory history"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "done")

	moved := filepath.Join(t.TempDir(), "sessions")
	if err := os.Rename(root, moved); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(filepath.Base(root), root); err != nil {
		t.Fatal(err)
	}
	branch, err := service.Fork(ctx, source.ID, "current")
	if err != nil {
		t.Fatal(err)
	}
	child, err := service.Resume(ctx, branch.Session.ID, Override{})
	if err != nil || child.Backend != "memory" || value(child.Metadata.ForkedFrom) != source.ID ||
		len(child.Messages) != 1 || child.Messages[0].Text() != "memory history" {
		t.Fatalf("resumed memory fork: %+v, %v", child, err)
	}
}

type forkRemoteSender struct{}

func (forkRemoteSender) SendToolCall(context.Context, tools.RemoteRequest) error {
	return errors.New("unexpected tool dispatch in fork test")
}

func TestForkPersistsToolRefsOrderedByEffectiveModelName(t *testing.T) {
	ctx := testContext(t)
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	remote := tools.NewRemote(registry, nil)
	host, err := remote.Attach("z-host", forkRemoteSender{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { remote.Drop(host, "test finished") })
	if _, err := remote.RegisterHost(host, "z-host", []tools.Spec{{Name: "Zulu", LLMName: ptr("Alpha")}}); err != nil {
		t.Fatal(err)
	}
	service, store, root := fileService(t, ctx, Options{Tools: registry})
	const source = "fork-mixed-tools"
	seedHistory(t, root, source, `{"tools":["Read","z-host.Zulu"]}`,
		`{"uuid":"seed","role":"user","content":"retain history"}`)
	original, err := service.Resume(ctx, source, Override{})
	if err != nil {
		t.Fatal(err)
	}
	branch, err := service.Fork(ctx, source, "current")
	if err != nil {
		t.Fatal(err)
	}
	id := branch.Session.ID
	meta, err := store.LoadMetadata(id)
	want := []string{"Read", "z-host.Zulu"}
	if err != nil || meta == nil {
		t.Fatalf("fork metadata: %+v, %v", meta, err)
	}
	if !reflect.DeepEqual(value(meta.Tools), want) || !reflect.DeepEqual(value(branch.Session.Metadata.Tools), want) {
		t.Fatalf("fork tools: disk=%v receipt=%v, want %v", value(meta.Tools), value(branch.Session.Metadata.Tools), want)
	}
	if result, err := service.Release(ctx, id); err != nil || !result.Released {
		t.Fatalf("release fork: %+v, %v", result, err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || !reflect.DeepEqual(cold.Messages, branch.Session.Messages) || len(cold.Messages) != 1 || cold.Messages[0].Text() != "retain history" {
		t.Fatalf("resumed history: %+v, %v", cold.Messages, err)
	}
	if !reflect.DeepEqual(original.Execution.Declarations, branch.Session.Execution.Declarations) || !reflect.DeepEqual(original.Execution.Declarations, cold.Execution.Declarations) {
		t.Fatalf("tool declarations changed across fork: parent=%v hot=%v cold=%v", original.Execution.Declarations, branch.Session.Execution.Declarations, cold.Execution.Declarations)
	}
}

func TestForkToolArgumentsMatchStagedJSONAndColdHistory(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const source = "legacy-tool-input"
	const input = `{ "file_path" : "old.txt", "data" : [ 1, { "a" : "<>&\u4e2d", "b": null } ] }`
	const canonical = `{"file_path":"old.txt","data":[1,{"a":"<>&\u4e2d","b":null}]}`
	seedHistory(t, root, source, `{}`,
		`{"uuid":"u1","role":"user","content":"read the file"}`,
		`{"uuid":"a1","parent_uuid":"u1","role":"assistant","content_blocks":[{"type":"tool_use","id":"call-1","name":"Read","input":`+input+`}]}`,
		`{"uuid":"t1","parent_uuid":"a1","role":"tool","tool_call_id":"call-1","content":"file contents"}`,
	)
	original, err := service.Resume(ctx, source, Override{})
	if err != nil || len(original.Messages) != 3 || len(original.Messages[1].Blocks) != 1 || string(original.Messages[1].Blocks[0].Input) != input {
		t.Fatalf("legacy source did not retain raw tool input: %+v, %v", original.Messages, err)
	}
	branch, err := service.Fork(ctx, source, "current")
	if err != nil {
		t.Fatal(err)
	}
	id := branch.Session.ID
	hot, err := service.Get(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	if result, err := service.Release(ctx, id); err != nil || !result.Released {
		t.Fatalf("release fork: %+v, %v", result, err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	history, err := os.ReadFile(filepath.Join(root, id, "history.jsonl"))
	if err != nil || !bytes.Contains(history, []byte(`"input":`+canonical)) {
		t.Fatalf("published tool input is not canonical: %s, %v", history, err)
	}
	for i, messages := range [][]conversation.Message{branch.Session.Messages, hot.Messages, cold.Messages} {
		if len(messages) != 3 || len(messages[1].Blocks) != 1 || string(messages[1].Blocks[0].Input) != canonical {
			t.Errorf("snapshot %d differs from published tool input: %+v", i, messages)
		}
	}
}

func TestForkCancellationAndNotificationsFollowPublication(t *testing.T) {
	type notification struct {
		kind, id string
	}
	notifications := make(chan notification, 16)
	var file *storage.FileStore
	ctx, service, store, _ := forkTestService(t, Options{
		OnCreate: func(id string, _ storage.Metadata) {
			meta, err := file.LoadMetadata(id)
			listed, listErr := file.IsListedSession(id)
			if err != nil || meta == nil || value(meta.ForkedFrom) != forkTestParent || !listed || listErr != nil {
				t.Errorf("materialization notification preceded file publication: %+v, %v, %v, %v", meta, err, listed, listErr)
			}
			notifications <- notification{"materialized", id}
		},
		OnChange: func(id string) { notifications <- notification{"changed", id} },
	})
	file = store.FileStore
	for len(notifications) != 0 {
		<-notifications
	}
	prepared := make(chan struct{})
	var attempted string
	cancelCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	store.stage = func(ctx context.Context, content storage.ForkContent) (storage.ForkStage, error) {
		stage, err := store.FileStore.StageFork(ctx, content)
		if err != nil {
			return nil, err
		}
		close(prepared)
		<-ctx.Done()
		return &observedForkStage{ForkStage: stage, publish: func(ctx context.Context, id string) (storage.MessageLog, error) {
			attempted = id
			return stage.Publish(ctx, id)
		}}, nil
	}
	result := make(chan error, 1)
	go func() {
		_, err := service.Fork(cancelCtx, forkTestParent, "current")
		result <- err
	}()
	select {
	case <-prepared:
	case err := <-result:
		t.Fatalf("fork returned before staging: %v", err)
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	if rows, err := service.List(ctx, ListFilter{}); err != nil || len(rows) != 1 || rows[0].ID != forkTestParent {
		t.Fatalf("in-flight fork leaked into list: %+v, %v", rows, err)
	}
	cancel()
	if err := <-result; !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled fork: %v", err)
	}
	if attempted == "" {
		t.Fatal("publication was not reached")
	}
	if _, err := service.Resume(ctx, attempted, Override{}); !errors.Is(err, ErrNotFound) {
		t.Fatalf("canceled fork was resumable: %v", err)
	}
	if _, err := service.ResolveSession(ctx, attempted); !errors.Is(err, ErrNotFound) {
		t.Fatalf("canceled fork resolved to a canonical ID: %v", err)
	}
	select {
	case notice := <-notifications:
		t.Fatalf("notified before publication: %+v", notice)
	default:
	}

	committing, cancelCommit := context.WithCancel(ctx)
	defer cancelCommit()
	store.stage = func(ctx context.Context, content storage.ForkContent) (storage.ForkStage, error) {
		stage, err := store.FileStore.StageFork(ctx, content)
		if err != nil {
			return nil, err
		}
		return &observedForkStage{ForkStage: stage, publish: func(ctx context.Context, id string) (storage.MessageLog, error) {
			log, err := stage.Publish(ctx, id)
			if err == nil {
				cancelCommit()
			}
			return log, err
		}}, nil
	}
	branch, err := service.Fork(committing, forkTestParent, "current")
	if err != nil || committing.Err() == nil || branch.Session.ID == "" || branch.Draft != "" {
		t.Fatalf("committed fork receipt: %+v, %v", branch, err)
	}
	child := branch.Session.ID
	for _, kind := range []string{"materialized", "changed"} {
		select {
		case notice := <-notifications:
			if notice != (notification{kind, child}) {
				t.Fatalf("unexpected fork notification: %+v", notice)
			}
		default:
			t.Fatalf("missing fork notification %q", kind)
		}
	}
	if result, err := service.Release(ctx, child); err != nil || !result.Released {
		t.Fatalf("release committed fork: %+v, %v", result, err)
	}
	resumed, err := service.Resume(ctx, child, Override{})
	if err != nil || value(resumed.Metadata.ForkedFrom) != forkTestParent || resumed.Execution.System.Append != "  retained\n第二行\n" ||
		!reflect.DeepEqual(branch.Session.Messages, resumed.Messages) {
		t.Fatalf("resumed fork: %+v, %v", resumed, err)
	}
}

func TestForkReservesCanonicalKeyWithoutBlockingOtherSessions(t *testing.T) {
	ctx, service, store, _ := forkTestService(t, Options{})
	publishing, resume := pauseForkPublication(t, ctx, service, store)
	id := waitForkPublication(t, ctx, publishing)
	alias := strings.ToUpper(id)
	wait, cancel := context.WithTimeout(ctx, 100*time.Millisecond)
	defer cancel()
	if _, err := service.Create(wait, CreateOptions{ID: &alias}); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("create bypassed the reserved fork key: %v", err)
	}
	if _, err := service.Create(ctx, CreateOptions{ID: ptr("unrelated")}); err != nil {
		t.Fatalf("fork blocked unrelated creation: %v", err)
	}
	if _, err := service.ResolveSession(ctx, id); !errors.Is(err, ErrNotFound) {
		t.Fatalf("unpublished fork resolved to a session: %v", err)
	}
	branch, err := resume()
	if err != nil || branch.Session.ID != id {
		t.Fatalf("fork after claim competition: %+v, %v", branch, err)
	}
	adopted, err := service.Create(ctx, CreateOptions{ID: &id})
	if err != nil || value(adopted.Metadata.ForkedFrom) != forkTestParent || !reflect.DeepEqual(adopted.Messages, branch.Session.Messages) {
		t.Fatalf("create did not adopt the complete fork: %+v, %v", adopted, err)
	}
}

func TestForkCommitSettlesWhenServiceCloses(t *testing.T) {
	ctx, service, store, root := forkTestService(t, Options{})
	publishing, resume := pauseForkPublication(t, ctx, service, store)
	id := waitForkPublication(t, ctx, publishing)
	closed := make(chan error, 1)
	go func() { closed <- service.Close(ctx) }()
	select {
	case <-service.admissionClosed:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	select {
	case err := <-closed:
		t.Fatalf("service closed with a fork commit in progress: %v", err)
	default:
	}
	branch, err := resume()
	if err != nil || branch.Session.ID != id || value(branch.Session.Metadata.ForkedFrom) != forkTestParent {
		t.Fatalf("fork receipt during close: %+v, %v", branch, err)
	}
	if err := <-closed; err != nil {
		t.Fatal(err)
	}
	fresh, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	reopened := NewService(ctx, Options{File: fresh, Config: service.options.Config})
	closeLifecycleService(t, reopened)
	cold, err := reopened.Resume(ctx, id, Override{})
	if err != nil || value(cold.Metadata.ForkedFrom) != forkTestParent || !reflect.DeepEqual(cold.Messages, branch.Session.Messages) {
		t.Fatalf("cold fork after closing: %+v, %v", cold, err)
	}
}

func pauseForkPublication(t *testing.T, ctx context.Context, service *Service, store *forkTestStore) (<-chan string, func() (ForkResult, error)) {
	t.Helper()
	publishing := make(chan string, 1)
	release := make(chan struct{})
	forkCtx, cancel := context.WithCancel(ctx)
	t.Cleanup(cancel)
	store.stage = func(ctx context.Context, content storage.ForkContent) (storage.ForkStage, error) {
		stage, err := store.FileStore.StageFork(ctx, content)
		if err != nil {
			return nil, err
		}
		return &observedForkStage{ForkStage: stage, publish: func(ctx context.Context, id string) (storage.MessageLog, error) {
			publishing <- id
			select {
			case <-release:
				return stage.Publish(ctx, id)
			case <-ctx.Done():
				return nil, ctx.Err()
			}
		}}, nil
	}
	type result struct {
		fork ForkResult
		err  error
	}
	settled := make(chan result, 1)
	go func() {
		branch, err := service.Fork(forkCtx, forkTestParent, "current")
		settled <- result{branch, err}
	}()
	return publishing, func() (ForkResult, error) {
		close(release)
		select {
		case reply := <-settled:
			return reply.fork, reply.err
		case <-ctx.Done():
			return ForkResult{}, ctx.Err()
		}
	}
}

func waitForkPublication(t *testing.T, ctx context.Context, publishing <-chan string) string {
	t.Helper()
	select {
	case id := <-publishing:
		return id
	case <-ctx.Done():
		t.Fatal(ctx.Err())
		return ""
	}
}

type observedForkStage struct {
	storage.ForkStage
	publish func(context.Context, string) (storage.MessageLog, error)
}

func (s *observedForkStage) Publish(ctx context.Context, id string) (storage.MessageLog, error) {
	return s.publish(ctx, id)
}

func forkTestService(t *testing.T, opts Options) (context.Context, *Service, *forkTestStore, string) {
	t.Helper()
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	store := &forkTestStore{FileStore: file}
	config := serviceConfig(t)
	opts.File = store
	opts.Config = func() *settings.Config { return config }
	service := NewService(ctx, opts)
	closeLifecycleService(t, service)
	seedHistory(t, root, forkTestParent, `{"append_system_prompt":"  retained\n第二行\n"}`,
		`{"uuid":"source-user","role":"user","content":"original history"}`)
	if _, err := service.Resume(ctx, forkTestParent, Override{}); err != nil {
		t.Fatal(err)
	}
	return ctx, service, store, root
}

func TestStaleBranchTargetsHaveNoEffects(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "window"
	seedHistory(t, root, id, `{}`,
		`{"uuid":"old","role":"user","content":"before compact"}`,
		`{"uuid":"summary","role":"user","content":"[Compact] text","unzip_last_uuid":"old"}`,
		`{"uuid":"gone","role":"assistant","parent_uuid":"summary","content_blocks":[]}`,
		`{"uuid":"draft","role":"user","parent_uuid":"summary","content":"in window"}`)
	before, events := coverageSubscription(t, ctx, service, id, "reader")
	path := filepath.Join(root, id, "history.jsonl")
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	for _, target := range []string{"old", "gone", "", " \t"} {
		if child, err := service.Fork(ctx, id, target); !errors.Is(err, ErrInvalidInput) || child.Session.ID != "" || !strings.Contains(err.Error(), "active window") {
			t.Errorf("fork to %q: %q, %v", target, child.Session.ID, err)
		}
		if draft, err := service.Rewind(ctx, id, target); !errors.Is(err, ErrInvalidInput) || draft != nil || !strings.Contains(err.Error(), "active window") {
			t.Errorf("rewind to %q: %v, %v", target, draft, err)
		}
	}
	if after, err := service.Get(ctx, id); err != nil || !reflect.DeepEqual(after.Messages, before.Messages) || len(events) != 0 {
		t.Errorf("state changed: %+v, %d events, %v", after.Messages, len(events), err)
	}
	if got, err := os.ReadFile(path); err != nil || !bytes.Equal(data, got) {
		t.Errorf("source changed: %s, %v", got, err)
	}
	if list, err := service.List(ctx, ListFilter{}); err != nil || len(list) != 1 || list[0].ID != id {
		t.Errorf("sessions: %+v, %v", list, err)
	}
	if dirs, err := os.ReadDir(root); err != nil || len(dirs) != 1 {
		t.Errorf("fork created files: %v, %v", dirs, err)
	}
}

func TestForkUsesActiveOccurrenceAndParent(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "duplicate"
	seedHistory(t, root, id, `{}`,
		`{"uuid":"same","role":"user","content":"wrong draft"}`,
		`{"uuid":"summary","role":"user","content":"[Compact] text","unzip_last_uuid":"same"}`,
		`{"uuid":"old","role":"user","parent_uuid":"summary","content":"abandoned"}`,
		`{"uuid":"same","role":"user","parent_uuid":"summary","content":"right draft"}`)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		target, draft string
		size          int
	}{{"same", "right draft", 1}, {"summary", "[Compact] text", 0}} {
		fork, err := service.Fork(ctx, id, tc.target)
		if err != nil || fork.Draft != tc.draft || len(fork.Session.Messages) != tc.size || tc.size == 1 && fork.Session.Messages[0].Text() != "[Compact] text" {
			t.Errorf("fork at %q: %+v, %q, %v", tc.target, fork.Session.Messages, fork.Draft, err)
		}
	}
	if draft, err := service.Rewind(ctx, id, "same"); err != nil || value(draft) != "right draft" {
		t.Fatalf("rewind: %v, %v", draft, err)
	}
}

func TestRewindRejectsInheritedParentCycle(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{})
	const id = "cycle"
	seedHistory(t, root, id, `{}`,
		`{"role":"user","uuid":"a","parent_uuid":"b","content":"first"}`,
		`{"role":"user","uuid":"b","parent_uuid":"a","content":"second"}`,
		`{"role":"user","uuid":"l","parent_uuid":"b","content":"leaf"}`)
	before, events := coverageSubscription(t, ctx, service, id, "observer")
	path := filepath.Join(root, id, "history.jsonl")
	original, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	for _, target := range []string{"a", "b", "l"} {
		if draft, err := service.Rewind(ctx, id, target); !errors.Is(err, ErrInvalidInput) || draft != nil {
			t.Errorf("rewind %q: %v, %v", target, draft, err)
		}
	}
	if after, err := service.Get(ctx, id); err != nil || !reflect.DeepEqual(after.Messages, before.Messages) || len(events) != 0 {
		t.Errorf("rejected rewind changed messages or published %d events: %v", len(events), err)
	}
	if data, err := os.ReadFile(path); err != nil || !bytes.Equal(data, original) {
		t.Fatalf("rewind changed source history: %v", err)
	}
}

func TestForkRejectsChangedLeafBeforeStaging(t *testing.T) {
	ctx, service, store, root := forkTestService(t, Options{})
	store.stage = func(context.Context, storage.ForkContent) (storage.ForkStage, error) {
		t.Fatal("staged a fork outside the selected window")
		return nil, nil
	}
	// The durable snapshot has acquired a different leaf since Resume.
	path := filepath.Join(root, forkTestParent, "history.jsonl")
	original, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	changed := append(original, []byte(`{"role":"user","uuid":"outside","content":"old"}`+"\n")...)
	if err := os.WriteFile(path, changed, 0o600); err != nil {
		t.Fatal(err)
	}
	if branch, err := service.Fork(ctx, forkTestParent, "current"); !errors.Is(err, ErrInvalidInput) || branch.Session.ID != "" {
		t.Fatalf("published divergent child: %s, %v", branch.Session.ID, err)
	}
	if data, err := os.ReadFile(path); err != nil || !bytes.Equal(data, changed) {
		t.Fatalf("changed source: %v", err)
	}
}
