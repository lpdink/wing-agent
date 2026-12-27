package storage

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"slices"
	"sync"
	"syscall"
	"testing"
	"time"
)

func TestMetadataRepairPreservesHistoryAndExactUsage(t *testing.T) {
	store := openFileStore(t)
	dir := pathIn(store.root, bindingTestID)
	path := pathIn(dir, metadataFile)
	writeAt(t, pathIn(dir, historyFile), []byte(oldRecord+"\n"))
	// An invalid setting must not partially install an override or rewrite the source.
	for _, broken := range []string{
		`{"session_name":"untrusted","tools":["Write"],"yolo":"sometimes"}`,
		`{"session_name":"untrusted","max_turns":2.5}`,
		`{"session_name":"untrusted","usage":{"turns":"1_"}}`,
		`{"session_name":"untrusted","creation":[]}`,
		`{"session_name":"untrusted","usage":[]}`,
		`{"session_name":"truncated`,
	} {
		writeAt(t, path, []byte(broken))
		rows, err := store.ReadSummaries(t.Context(), nil)
		must(t, err)
		if len(rows) != 1 || rows[0].FirstUserMessage == nil || *rows[0].FirstUserMessage != "confirmed" || rows[0].Metadata.Tools != nil {
			t.Fatalf("summary with %s: %+v", broken, rows)
		}
		assertHistoryBytes(t, path, []byte(broken))
	}
	writeAt(t, path, []byte(`{"tools":["Read"],"yolo":"YES","max_turns":3.0,"usage":{"turns":2e1,"tool_calls":false,"prompt_tokens":9223372036854775811,"cached_tokens":9223372036854775822}}`))
	meta, err := store.LoadMetadata(bindingTestID)
	must(t, err)
	if meta == nil || meta.Yolo == nil || !*meta.Yolo || meta.MaxTurns == nil || *meta.MaxTurns != 3 || meta.Usage == nil || meta.Usage.Turns != 20 || meta.Usage.ToolCalls != 0 {
		t.Fatalf("repaired metadata: %+v", meta)
	}
	meta.Usage.CachedTokens = 9
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	result, err := log.(*fileLog).CommitBinding(*meta, nil)
	if result != Committed || err != nil {
		t.Fatalf("metadata-only commit: %v, %v", result, err)
	}
	var saved struct {
		Usage map[string]json.Number `json:"usage"`
	}
	data, err := os.ReadFile(path)
	must(t, err)
	must(t, json.Unmarshal(data, &saved))
	if saved.Usage["prompt_tokens"] != "9223372036854775811" || saved.Usage["cached_tokens"] != "9" {
		t.Fatalf("unrelated counter changed or explicit edit lost: %s", data)
	}
	fresh, err := NewFile(store.root)
	must(t, err)
	reopened, err := fresh.OpenLog(bindingTestID)
	must(t, err)
	requireBinding(t, fresh, reopened, []string{"Read"}, oldRecord)
}

func TestBindingAndAuxWritesCannotPartiallyReplaceMetadata(t *testing.T) {
	for _, store := range []testStore{openFileStore(t), NewMemory()} {
		t.Run(store.Name(), func(t *testing.T) {
			log, err := store.OpenLog(bindingTestID)
			must(t, err)
			must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
			appendRecord(t, log, oldRecord)
			const reserved = "MetaData"
			if raw, err := log.ReadAux(reserved); raw != nil || !errors.Is(err, ErrInvalidName) {
				t.Fatalf("metadata leaked via aux: %s, %v", raw, err)
			}
			if err := log.WriteAux(reserved, json.RawMessage(`{"tools":[]}`)); !errors.Is(err, ErrInvalidName) {
				t.Fatalf("metadata overwritten via aux: %v", err)
			}
			if err := log.DeleteAux(reserved); !errors.Is(err, ErrInvalidName) {
				t.Fatalf("metadata removed via aux: %v", err)
			}
			if err := log.WriteAux("pending_compact", json.RawMessage(`null`)); !errors.Is(err, ErrInvalidRecord) {
				t.Fatalf("invalid aux accepted: %v", err)
			}
			committer := log.(interface {
				CommitBinding(Metadata, []json.RawMessage) (WriteResult, error)
			})
			records := []json.RawMessage{json.RawMessage(newRecord), json.RawMessage(`{"text":"\ud800\u0041"}`)}
			if result, err := committer.CommitBinding(bindingMetadata("Write"), records); result != NotCommitted || !errors.Is(err, ErrInvalidRecord) {
				t.Fatalf("partial batch: %v, %v", result, err)
			}
			requireBinding(t, store, log, []string{"Read"}, oldRecord)
			if result, err := committer.CommitBinding(bindingMetadata(), records[:1]); result != Committed || err != nil {
				t.Fatalf("repaired batch: %v, %v", result, err)
			}
			log.Seal()
			fresh, err := store.OpenLog(bindingTestID)
			must(t, err)
			requireBinding(t, store, fresh, []string{}, oldRecord, newRecord)
		})
	}
}

func TestSummarySelectionFailsAsAUnitAndCanBeRetried(t *testing.T) {
	for _, store := range []testStore{openFileStore(t), NewMemory()} {
		t.Run(store.Name(), func(t *testing.T) {
			must(t, store.SaveMetadata("visible", Metadata{Tags: []string{"keep"}}))
			if rows, err := store.ReadSummaries(t.Context(), []string{"visible", "../outside"}); !errors.Is(err, ErrInvalidName) || rows != nil {
				t.Fatalf("partial selection: %+v, %v", rows, err)
			}
			ctx, cancel := context.WithCancel(t.Context())
			cancel()
			if rows, err := store.ReadSummaries(ctx, nil); !errors.Is(err, context.Canceled) || rows != nil {
				t.Fatalf("canceled read: %+v, %v", rows, err)
			}
			rows, err := store.ReadSummaries(t.Context(), []string{"visible"})
			must(t, err)
			if len(rows) != 1 || !slices.Equal(rows[0].Metadata.Tags, []string{"keep"}) {
				t.Fatalf("retry lost original metadata: %+v", rows)
			}
		})
	}
}

func TestUnavailableSessionRootCannotBecomeAnEmptyStore(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	must(t, store.SaveMetadata(bindingTestID, bindingMetadata("Read")))
	appendRecord(t, log, oldRecord)
	must(t, log.WriteAux("pending_compact", json.RawMessage(`{"saved":true}`)))
	// A broken path above both live and archived IDs prevents resolving either side of a move.
	backup := store.root + ".saved"
	must(t, os.Rename(store.root, backup))
	must(t, os.Symlink(store.root, store.root))
	if rows, err := store.ReadSummaries(t.Context(), nil); rows != nil || !errors.Is(err, syscall.ELOOP) {
		t.Fatalf("listing treated outage as empty: %+v, %v", rows, err)
	}
	if meta, err := store.LoadMetadata(bindingTestID); meta != nil || !errors.Is(err, syscall.ELOOP) {
		t.Fatalf("metadata treated outage as missing: %+v, %v", meta, err)
	}
	if raw, err := log.ReadAux("pending_compact"); raw != nil || !errors.Is(err, syscall.ELOOP) {
		t.Fatalf("auxiliary state treated outage as missing: %q, %v", raw, err)
	}
	if err := log.Scan(func(json.RawMessage) bool { t.Fatal("unresolved history"); return false }); !errors.Is(err, syscall.ELOOP) {
		t.Fatalf("history treated outage as empty: %v", err)
	}
	if err := store.Archive(bindingTestID, time.Now()); !errors.Is(err, syscall.ELOOP) {
		t.Fatalf("archive during outage: %v", err)
	}
	if result, err := commitTestBinding(log, bindingMetadata(), newRecord); result != NotCommitted || !errors.Is(err, syscall.ELOOP) {
		t.Fatalf("binding during outage: %v, %v", result, err)
	}
	must(t, os.Remove(store.root))
	must(t, os.Rename(backup, store.root))
	requireBinding(t, store, log, []string{"Read"}, oldRecord)
	if raw, err := log.ReadAux("pending_compact"); string(raw) != `{"saved":true}` || err != nil {
		t.Fatalf("auxiliary state after repair: %q, %v", raw, err)
	}
	appendRecord(t, log, laterRecord)
	must(t, store.Archive(bindingTestID, time.Now()))
	must(t, store.Unarchive(bindingTestID))
	fresh, err := store.OpenLog(bindingTestID)
	must(t, err)
	requireBinding(t, store, fresh, []string{"Read"}, oldRecord, laterRecord)
}

func TestSummaryCannotPublishOldRootAfterReplacement(t *testing.T) {
	store := openFileStore(t)
	const id = "reused"
	must(t, store.SaveMetadata(id, Metadata{Tags: []string{"old"}}))
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	store.layout.RLock()
	unlock := sync.OnceFunc(store.lockCanonical(id))
	defer unlock()
	type result struct {
		rows []Summary
		err  error
	}
	done := make(chan result, 1)
	go func() {
		rows, err := store.ReadSummaries(ctx, nil)
		done <- result{rows, err}
	}()
	awaitSummaryLock(t, ctx, store, id)
	must(t, os.Rename(store.root, store.root+".old"))
	writeAt(t, pathIn(pathIn(store.root, id), metadataFile), []byte(`{"tags":["replacement"]}`))
	unlock()
	select {
	case got := <-done:
		if got.err != nil || len(got.rows) != 0 {
			t.Fatalf("summary raced with root replacement: %+v", got)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	rows, err := store.ReadSummaries(ctx, nil)
	must(t, err)
	if len(rows) != 1 || rows[0].ID != id || !slices.Equal(rows[0].Metadata.Tags, []string{"replacement"}) {
		t.Fatalf("new root missing: %+v", rows)
	}
}

func TestStagedHistoryAndMediaBelongToPublishedStore(t *testing.T) {
	type stagingStore interface {
		testStore
		StageFork(context.Context, ForkContent) (ForkStage, error)
	}
	for _, store := range []stagingStore{openFileStore(t), NewMemory()} {
		t.Run(store.Name(), func(t *testing.T) {
			content := forkFixture()
			const id = "published"
			data := readFixture(t, "python_media.bin")
			original := bytes.Clone(data)
			key := fmt.Sprintf("%x", sha256.Sum256(data))
			bad := fmt.Sprintf("%x", sha256.Sum256([]byte("missing")))
			content.Media = map[string][]byte{key: data, bad: data}
			stage, err := store.StageFork(t.Context(), content)
			must(t, err)
			defer stage.Discard()
			data[0] ^= 1
			if ok, err := store.MediaExists(id, key); err != nil || ok {
				t.Fatalf("unpublished media visible: %t, %v", ok, err)
			}
			log, err := stage.Publish(t.Context(), id)
			must(t, err)
			if _, err := stage.Publish(t.Context(), "second"); !errors.Is(err, fs.ErrClosed) {
				t.Fatalf("stage reused: %v", err)
			}
			if ok, err := store.MediaExists(id, key); err != nil || !ok {
				t.Fatalf("missing media: %t, %v", ok, err)
			}
			if got, err := store.ReadMedia(id, bad); err != nil || got != nil {
				t.Fatalf("published mismatched bytes: %d, %v", len(got), err)
			}
			if got, err := store.ReadMedia(id, key); err != nil || !bytes.Equal(got, original) {
				t.Fatalf("published media changed: %d, %v", len(got), err)
			}
			if rows := readRecords(t, log); !slices.Equal(rows, []string{string(content.Records[0])}) {
				t.Fatalf("lost history on media failure: %v", rows)
			}
		})
	}
}
