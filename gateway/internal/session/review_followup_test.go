package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestCloseWaitsForCanceledBackgroundSummary(t *testing.T) {
	for _, supersede := range []bool{false, true} {
		name := "shutdown"
		if supersede {
			name = "replace_before_shutdown"
		}
		t.Run(name, func(t *testing.T) {
			ctx := testContext(t)
			started, canceled, release := make(chan struct{}), make(chan struct{}), make(chan struct{})
			var unblock sync.Once
			defer unblock.Do(func() { close(release) })
			service, store, root := fileService(t, ctx, Options{
				Summarize: func(ctx context.Context, _ CompactRequest) (Summary, error) {
					close(started)
					<-ctx.Done()
					close(canceled)
					<-release
					return Summary{Text: "<summary>too late</summary>"}, nil
				},
				Run: func(ctx context.Context, turn *Turn) Result {
					if err := turn.CommitInput(ctx); err != nil {
						return Result{Err: err}
					}
					if err := turn.PrepareContext(ctx); err != nil {
						return Result{Err: err}
					}
					return Result{Err: turn.StartPreparedCompaction(ctx)}
				},
			})
			const id = "closing-background"
			seedHistory(t, root, id, `{"session_name":"background"}`, `{"uuid":"u1","role":"user","content":"`+strings.Repeat("old context ", 20)+`"}`)
			watch := serviceWatcher(t, ctx, service, id, "watch")
			owner, err := service.hot(id)
			if err != nil {
				t.Fatal(err)
			}
			if err := change(ctx, owner, func(st *state) error {
				st.managed.binding.limits = &conversation.CompactLimits{WindowTokens: 30, KeepRecentTokens: 10}
				return nil
			}); err != nil {
				t.Fatal(err)
			}
			if err := service.Post(ctx, id, Input{RequestID: "start", Content: "start auto compaction"}); err != nil {
				t.Fatal(err)
			}
			waitForBarrier(t, ctx, started, "background summary did not start")
			awaitEvent(t, ctx, watch, "done")
			if supersede {
				if _, err := service.Update(ctx, id, UpdateOptions{Agent: ptr("probe-agent")}); err != nil {
					t.Fatal(err)
				}
				waitForBarrier(t, ctx, canceled, "template replacement did not cancel old summary")
			}
			deadline, cancel := context.WithTimeout(ctx, 100*time.Millisecond)
			defer cancel()
			if err := service.Close(deadline); !errors.Is(err, context.DeadlineExceeded) {
				t.Fatalf("close reported settlement while the provider could still use dependencies: %v", err)
			}
			waitForBarrier(t, ctx, canceled, "shutdown did not cancel the summary")
			unblock.Do(func() { close(release) })
			if err := service.Close(ctx); err != nil {
				t.Fatal(err)
			}
			log, err := store.OpenLog(id)
			if err != nil {
				t.Fatal(err)
			}
			if raw, err := log.ReadAux(conversation.PendingCompactKey); err != nil || len(raw) != 0 {
				t.Fatalf("canceled summary published pending state: %s, %v", raw, err)
			}
		})
	}
}

func waitForBarrier(t *testing.T, ctx context.Context, barrier <-chan struct{}, message string) {
	t.Helper()
	select {
	case <-barrier:
	case <-ctx.Done():
		t.Fatal(message)
	}
}

type historyBarrierStore struct {
	Backend
	marker  string
	entered chan struct{}
	release chan struct{}
}

func (s historyBarrierStore) OpenLog(id string) (storage.MessageLog, error) {
	log, err := s.Backend.OpenLog(id)
	if err != nil {
		return nil, err
	}
	return historyBarrierLog{log, s.marker, s.entered, s.release}, nil
}

type historyBarrierLog struct {
	storage.MessageLog
	marker  string
	entered chan struct{}
	release chan struct{}
}

func (l historyBarrierLog) AppendBatch(records []json.RawMessage) (storage.WriteResult, error) {
	if slices.ContainsFunc(records, func(row json.RawMessage) bool { return bytes.Contains(row, []byte(l.marker)) }) {
		close(l.entered)
		<-l.release
	}
	return l.MessageLog.AppendBatch(records)
}

func TestCloseHonorsDeadlineDuringDurableAskSettlement(t *testing.T) {
	ctx := testContext(t)
	file, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	store := historyBarrierStore{file, `"type":"ask_settled"`, make(chan struct{}), make(chan struct{})}
	var unblock sync.Once
	defer unblock.Do(func() { close(store.release) })
	config := serviceConfig(t)
	service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }, Run: func(ctx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(ctx); err != nil {
			return Result{Err: err}
		}
		_, err := turn.Ask(ctx, "ask", json.RawMessage(`[{"id":"q","question":"Choose"}]`), time.Minute)
		return Result{Err: err}
	}})
	const id = "settling"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
		t.Fatal(err)
	}
	watch := serviceWatcher(t, ctx, service, id, "watch")
	if err := service.Post(ctx, id, Input{RequestID: "start", Content: "ask"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, watch, "ask")
	deadline, cancel := context.WithCancel(ctx)
	defer cancel()
	result := make(chan error, 1)
	go func() { result <- service.Close(deadline) }()
	waitForBarrier(t, ctx, store.entered, "shutdown did not start durable Ask settlement")
	cancel()
	select {
	case err := <-result:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("close while settlement is in flight: %v", err)
		}
	case <-ctx.Done():
		t.Fatal("Close waited for the blocked settlement after its caller was canceled")
	}
	unblock.Do(func() { close(store.release) })
	if err := service.Close(ctx); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, watch, "ask_settled")
}

func TestClosedServiceRejectsColdMutations(t *testing.T) {
	ctx := testContext(t)
	service, store, root := fileService(t, ctx, Options{})
	const id = "cold-untouched"
	seedHistory(t, root, id, `{"session_name":"cold"}`, `{"uuid":"u1","role":"user","content":"seed"}`)
	seedHistory(t, root, "archived", `{"session_name":"archived"}`, `{"uuid":"u1","role":"user","content":"seed"}`)
	if err := store.Archive("archived", time.Now()); err != nil {
		t.Fatal(err)
	}
	if err := service.Close(ctx); err != nil {
		t.Fatal(err)
	}
	operations := map[string]func() error{
		"tags": func() error { _, err := service.Tags(ctx, id, []string{"late"}, nil); return err },
		"upload file": func() error {
			_, err := service.UploadFile(ctx, id, "late.txt", []byte("late"))
			return err
		},
		"upload media": func() error {
			_, err := service.UploadMedia(ctx, id, "late.gif", []byte("GIF89a\x01\x00\x01\x00"))
			return err
		},
		"archive":       func() error { _, err := service.Archive(ctx, id, true); return err },
		"restore":       func() error { _, err := service.Archive(ctx, "archived", false); return err },
		"archive sweep": func() error { _, err := service.ArchiveIdle(ctx, time.Hour); return err },
		"materialize":   func() error { return service.EnsureDurable(ctx, id) },
		"send":          func() error { return service.Post(ctx, id, Input{RequestID: "late", Content: "late"}) },
	}
	for name, operation := range operations {
		if err := operation(); !errors.Is(err, ErrClosed) {
			t.Errorf("%s after close returned %v", name, err)
		}
	}
	entries, err := os.ReadDir(filepath.Join(root, id))
	if err != nil || len(entries) != 2 {
		t.Fatalf("closed service changed cold directory: %v, %v", entries, err)
	}
	meta, err := store.LoadMetadata(id)
	if err != nil || meta == nil || len(meta.Tags) != 0 {
		t.Fatalf("closed service changed cold metadata: %+v, %v", meta, err)
	}
	if _, err := service.ResolveSession(ctx, "archived"); !errors.Is(err, ErrArchived) {
		t.Fatalf("read-only resolution of the archived session after close: %v", err)
	}
}

type metadataBarrierStore struct {
	Backend
	blockedID string
	entered   chan struct{}
	release   chan struct{}
}

func (s *metadataBarrierStore) SaveMetadata(id string, meta storage.Metadata) error {
	if id == s.blockedID {
		select {
		case <-s.entered:
		default:
			close(s.entered)
			<-s.release
		}
	}
	return s.Backend.SaveMetadata(id, meta)
}

func TestFirstDraftWriteDoesNotBlockOtherKeysAndWaitCanCancel(t *testing.T) {
	ctx := testContext(t)
	file, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	store := &metadataBarrierStore{Backend: file, entered: make(chan struct{}), release: make(chan struct{})}
	var unblock sync.Once
	defer unblock.Do(func() { close(store.release) })
	config := serviceConfig(t)
	service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }, Run: func(ctx context.Context, turn *Turn) Result {
		return Result{Err: turn.CommitInput(ctx)}
	}})
	closeLifecycleService(t, service)
	first, err := service.Create(ctx, CreateOptions{})
	if err != nil {
		t.Fatal(err)
	}
	store.blockedID = first.ID
	posted := make(chan error, 1)
	go func() {
		posted <- service.Post(ctx, first.ID, Input{RequestID: "first", Content: "blocked first write"})
	}()
	waitForBarrier(t, ctx, store.entered, "first draft did not reach SaveMetadata")

	request, stop := context.WithTimeout(ctx, 250*time.Millisecond)
	defer stop()
	other, err := service.Create(request, CreateOptions{ID: ptr("unrelated")})
	if err != nil {
		t.Fatalf("unrelated create stalled behind first write: %v", err)
	}
	if _, err := service.Get(request, other.ID); err != nil {
		t.Fatalf("unrelated get stalled behind first write: %v", err)
	}
	if err := service.Post(request, other.ID, Input{RequestID: "other", Content: "independent"}); err != nil {
		t.Fatalf("unrelated post stalled behind first write: %v", err)
	}
	waiting, cancel := context.WithTimeout(ctx, 50*time.Millisecond)
	defer cancel()
	if err := service.Post(waiting, first.ID, Input{RequestID: "second", Content: "must cancel"}); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("waiting post did not honor its deadline: %v", err)
	}
	alias := strings.ToUpper(first.ID)
	claimCtx, cancelClaim := context.WithTimeout(ctx, 50*time.Millisecond)
	defer cancelClaim()
	if _, err := service.Create(claimCtx, CreateOptions{ID: &alias}); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("case-variant claim did not respect the pending draft write: %v", err)
	}
	closeCtx, cancelClose := context.WithTimeout(ctx, 50*time.Millisecond)
	defer cancelClose()
	if err := service.Close(closeCtx); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("close did not respect its deadline while a metadata write was authorized: %v", err)
	}
	unblock.Do(func() { close(store.release) })
	if err := <-posted; err != nil {
		t.Fatal(err)
	}
	if err := service.Close(ctx); err != nil {
		t.Fatal(err)
	}
}

func TestManualCompactCancellationUsesAuthorizationBoundary(t *testing.T) {
	for _, authorized := range []bool{false, true} {
		name := "during_summary"
		if authorized {
			name = "during_commit"
		}
		t.Run(name, func(t *testing.T) {
			ctx := testContext(t)
			root := t.TempDir()
			file, err := storage.NewFile(root)
			if err != nil {
				t.Fatal(err)
			}
			entered, release := make(chan struct{}), make(chan struct{})
			var unblock sync.Once
			defer unblock.Do(func() { close(release) })
			var store Backend = file
			if authorized {
				store = historyBarrierStore{file, "[Compact] review-digest", entered, release}
			}
			config := serviceConfig(t)
			service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }, Summarize: func(context.Context, CompactRequest) (Summary, error) {
				if !authorized {
					close(entered)
					<-release
				}
				return Summary{Text: "<summary>review-digest</summary>"}, nil
			}})
			closeLifecycleService(t, service)
			const id = "compacting"
			seedHistory(t, root, id, `{"session_name":"compacting"}`, `{"uuid":"u1","role":"user","content":"before"}`)
			if _, err := service.Resume(ctx, id, Override{}); err != nil {
				t.Fatal(err)
			}
			request, cancel := context.WithCancel(ctx)
			defer cancel()
			result := make(chan error, 1)
			go func() { _, err := service.Compact(request, id, ""); result <- err }()
			waitForBarrier(t, ctx, entered, "manual compact did not reach the test gate")
			cancel()
			if authorized {
				select {
				case err := <-result:
					t.Fatalf("authorized compact returned before the append settled: %v", err)
				case <-time.After(50 * time.Millisecond):
				}
				unblock.Do(func() { close(release) })
				if err := <-result; err != nil {
					t.Fatalf("authorized commit lost its success: %v", err)
				}
				snap, err := service.Get(ctx, id)
				if err != nil || len(snap.Messages) != 1 || !strings.HasPrefix(snap.Messages[0].Text(), "[Compact] review-digest") {
					t.Fatalf("authorized compact did not update confirmed history: %+v, %v", snap.Messages, err)
				}
			} else {
				select {
				case err := <-result:
					if !errors.Is(err, context.Canceled) {
						t.Fatalf("canceled summary returned %v", err)
					}
				case <-ctx.Done():
					t.Fatal("unauthorized summary waited for the provider after caller cancellation")
				}
				unblock.Do(func() { close(release) })
				if err := service.Close(ctx); err != nil {
					t.Fatal(err)
				}
				log, err := file.OpenLog(id)
				if err != nil {
					t.Fatal(err)
				}
				chain, err := loadChain(log, service.options.Logger, id)
				if err != nil || chain.Tip() != "u1" {
					t.Fatalf("canceled summary changed confirmed history: %v, %v", chain, err)
				}
			}
		})
	}
}

func TestManualCompactUsesCanonicalDraftOwner(t *testing.T) {
	ctx := testContext(t)
	summarized := make(chan CompactRequest, 1)
	service, store, _ := fileService(t, ctx, Options{Summarize: func(_ context.Context, req CompactRequest) (Summary, error) {
		summarized <- req
		return Summary{Text: "<summary>canonical digest</summary>"}, nil
	}})
	var draft Snapshot
	for range 5 {
		created, err := service.Create(ctx, CreateOptions{Override: Override{AppendSystemPrompt: ptr("draft override")}})
		if err != nil {
			t.Fatal(err)
		}
		draft = created
		if strings.ToUpper(draft.ID) != draft.ID {
			break
		}
	}
	actual := strings.ToUpper(draft.ID)
	if actual == draft.ID {
		t.Skip("generated IDs have no case variants")
	}
	if _, err := service.Create(ctx, CreateOptions{ID: &actual, Override: Override{AppendSystemPrompt: ptr("canonical override")}}); err != nil {
		t.Fatal(err)
	}
	if key, err := store.ResolveID(draft.ID); err != nil || key != actual {
		t.Skip("the workspace filesystem uses separate keys for these spellings")
	}
	watch := serviceWatcher(t, ctx, service, actual, "watch")
	if err := service.Post(ctx, actual, Input{RequestID: "before", Content: "canonical history"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, watch, "done")
	if _, err := service.Compact(ctx, draft.ID, ""); err != nil {
		t.Fatal(err)
	}
	request := <-summarized
	messages := request.Work.Request(request.Execution.System.Compose(), "")
	if request.SessionID != actual || request.Execution.System.Append != "canonical override" ||
		len(messages) != 3 || messages[1].Text() != "canonical history" {
		t.Fatalf("summarizer received a shadow draft context: %+v, %+v", request, messages)
	}
	if err := service.Post(ctx, actual, Input{RequestID: "after", Content: "after compact"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, watch, "done")
	warm, err := service.Get(ctx, draft.ID)
	if err != nil || warm.ID != actual || len(warm.Messages) != 2 ||
		!strings.HasPrefix(warm.Messages[0].Text(), "[Compact] canonical digest") || warm.Messages[1].Text() != "after compact" {
		t.Fatalf("generated spelling sees an independent chain after compact: %+v, %v", warm.Messages, err)
	}
	service.Unsubscribe(ctx, actual, "watch")
	if _, err := service.Release(ctx, actual); err != nil {
		t.Fatal(err)
	}
	cold, err := service.Resume(ctx, draft.ID, Override{})
	if err != nil || cold.ID != actual || value(cold.Metadata.AppendSystemPrompt) != "canonical override" ||
		!slices.EqualFunc(warm.Messages, cold.Messages, func(a, b conversation.Message) bool { return a.UUID == b.UUID }) {
		t.Fatalf("cold alias lost the compacted chain or override: %+v, %v", cold, err)
	}
}

func TestAutomaticCompactionWaitsForPrimaryResponseBoundary(t *testing.T) {
	for _, accepted := range []bool{false, true} {
		name := "primary_failed_before_headers"
		if accepted {
			name = "primary_headers"
		}
		t.Run(name, func(t *testing.T) {
			ctx := testContext(t)
			prepared := make(chan *Turn, 1)
			continueMain := make(chan struct{})
			started := make(chan CompactRequest, 2)
			allowExit := make(chan struct{})
			var releaseMain, releaseSummary sync.Once
			defer releaseMain.Do(func() { close(continueMain) })
			defer releaseSummary.Do(func() { close(allowExit) })
			service, _, root := fileService(t, ctx, Options{
				Summarize: func(ctx context.Context, req CompactRequest) (Summary, error) {
					started <- req
					select {
					case <-allowExit:
						return Summary{Text: "<summary>background</summary>"}, nil
					case <-ctx.Done():
						return Summary{}, ctx.Err()
					}
				},
				Run: func(ctx context.Context, turn *Turn) Result {
					if err := turn.CommitInput(ctx); err != nil {
						return Result{Err: err}
					}
					if err := turn.PrepareContext(ctx); err != nil {
						return Result{Err: err}
					}
					prepared <- turn
					<-continueMain
					if !accepted {
						return Result{Err: errors.New("primary failed before headers")}
					}
					if err := turn.StartPreparedCompaction(ctx); err != nil {
						return Result{Err: err}
					}
					return Result{Err: turn.StartPreparedCompaction(ctx)}
				},
			})
			const id = "prepared"
			seedHistory(t, root, id, `{"session_name":"prepared"}`, `{"uuid":"u1","role":"user","content":"`+strings.Repeat("old context ", 20)+`"}`)
			watch := serviceWatcher(t, ctx, service, id, "watch")
			owner, err := service.hot(id)
			if err != nil {
				t.Fatal(err)
			}
			if err := change(ctx, owner, func(st *state) error {
				st.managed.binding.limits = &conversation.CompactLimits{WindowTokens: 30, KeepRecentTokens: 10}
				return nil
			}); err != nil {
				t.Fatal(err)
			}
			if err := service.Post(ctx, id, Input{RequestID: "main", Content: "use old context"}); err != nil {
				t.Fatal(err)
			}
			var turn *Turn
			select {
			case turn = <-prepared:
			case <-ctx.Done():
				t.Fatal("primary turn did not prepare")
			}
			staged, err := invoke(ctx, owner, func(st *state) (bool, error) {
				return turn.preparedCompact != nil && st.background == nil && st.pendingCompact == nil, nil
			})
			if err != nil || !staged {
				t.Fatalf("primary preparation started a background provider request: %v, %v", staged, err)
			}
			releaseMain.Do(func() { close(continueMain) })
			awaitEvent(t, ctx, watch, "done")
			if accepted {
				select {
				case request := <-started:
					if request.Mode != "auto" || request.RequestID != "main" || request.Execution.Model.Name != "model" {
						t.Fatalf("incorrect preserved compaction request: %+v", request)
					}
				case <-ctx.Done():
					t.Fatal("main response did not launch the prepared summary")
				}
			}
			if err := turn.StartPreparedCompaction(ctx); !errors.Is(err, ErrStaleTurn) {
				t.Fatalf("finished turn was allowed to start deferred work: %v", err)
			}
			select {
			case request := <-started:
				t.Fatalf("unexpected second or unaccepted background request: %+v", request)
			default:
			}
			if turn.preparedCompact != nil {
				t.Fatal("finished turn retained a prepared summary")
			}
		})
	}
}

func TestServiceCloseWaitsForAdmittedColdTagWrite(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	const id = "cold-tag-write"
	seedHistory(t, root, id, `{"session_name":"cold"}`, `{"uuid":"u1","role":"user","content":"seed"}`)
	store := &metadataBarrierStore{Backend: file, blockedID: id, entered: make(chan struct{}), release: make(chan struct{})}
	var unblock sync.Once
	defer unblock.Do(func() { close(store.release) })
	service := NewService(ctx, Options{File: store})
	written := make(chan error, 1)
	go func() {
		_, err := service.Tags(ctx, id, []string{"admitted"}, nil)
		written <- err
	}()
	waitForBarrier(t, ctx, store.entered, "cold tag update did not reach SaveMetadata")
	deadline, cancel := context.WithTimeout(ctx, 50*time.Millisecond)
	defer cancel()
	if err := service.Close(deadline); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("close returned while cold write still owned storage: %v", err)
	}
	if _, err := service.Tags(ctx, id, []string{"late"}, nil); !errors.Is(err, ErrClosed) {
		t.Fatalf("cold mutation crossed the close admission gate: %v", err)
	}
	unblock.Do(func() { close(store.release) })
	if err := service.Close(ctx); err != nil {
		t.Fatal(err)
	}
	if err := <-written; err != nil {
		t.Fatal(err)
	}
	meta, err := file.LoadMetadata(id)
	if err != nil || meta == nil || !slices.Equal(meta.Tags, []string{"admitted"}) {
		t.Fatalf("cold write did not settle before successful close: %+v, %v", meta, err)
	}
}
