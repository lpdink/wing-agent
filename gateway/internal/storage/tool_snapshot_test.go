package storage

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"strings"
	"testing"
)

func TestToolSnapshotAlternatesOnlyOnSelectionWrites(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	defer log.Seal()
	meta := bindingMetadata("host.lookup")
	must(t, store.SaveMetadata(bindingTestID, meta))
	data := json.RawMessage(`{"description":"` + strings.Repeat("x", 128<<10) + `"}`)
	must(t, meta.StageTools(log, data))
	must(t, store.SaveMetadata(bindingTestID, meta))
	path := pathIn(pathIn(store.root, bindingTestID), meta.toolSlot()+".json")
	before, err := os.Stat(path)
	must(t, err)
	meta.Usage = &SessionUsage{LLMCalls: 1}
	must(t, store.SaveMetadata(bindingTestID, meta))
	after, err := os.Stat(path)
	must(t, err)
	small, err := encodeMetadata(meta)
	must(t, err)
	t.Logf("snapshot=%d metadata with usage=%d", len(data), len(small))
	if !os.SameFile(before, after) || !before.ModTime().Equal(after.ModTime()) || len(small) > 1024 {
		t.Fatal("usage write replaced or embedded schema")
	}
	candidate := meta
	must(t, candidate.StageTools(log, json.RawMessage(`{"next":true}`)))
	saved, err := store.LoadMetadata(bindingTestID)
	must(t, err)
	got, err := saved.ReadTools(log)
	must(t, err)
	if !bytes.Equal(data, got) || meta.toolSlot() == candidate.toolSlot() {
		t.Fatal("uncommitted snapshot became visible")
	}
	result, err := commitTestBinding(log, candidate, newRecord)
	if err != nil || result != Committed {
		t.Fatalf("commit: %v %v", result, err)
	}
	saved, err = store.LoadMetadata(bindingTestID)
	must(t, err)
	got, err = saved.ReadTools(log)
	if err != nil || string(got) != `{"next":true}` {
		t.Fatalf("snapshot: %s %v", got, err)
	}
	for _, raw := range []string{`{"tool_snapshot":null}`, `{"tools":[],"tool_snapshot":""}`, `{"tools":[],"tool_snapshot":"x` + strings.Repeat("0", 64) + `"}`} {
		if _, err := decodeMetadata([]byte(raw)); !errors.Is(err, ErrInvalidRecord) {
			t.Fatalf("bad pointer: %s, %v", raw, err)
		}
	}
}

func TestToolSnapshotReadFailurePreservesOriginal(t *testing.T) {
	store := openFileStore(t)
	meta := bindingMetadata("host.lookup")
	must(t, store.SaveMetadata(bindingTestID, meta))
	log, err := store.OpenLog(bindingTestID)
	must(t, err)
	defer log.Seal()
	must(t, meta.StageTools(log, json.RawMessage(`{"schema":true}`)))
	path := pathIn(pathIn(store.root, bindingTestID), meta.toolSlot()+".json")
	for _, bad := range []string{"", `{`, `{"schema":false}`} {
		must(t, os.WriteFile(path, []byte(bad), 0600))
		if _, err := meta.ReadTools(log); !errors.Is(err, ErrMetadataUnavailable) {
			t.Fatalf("corrupt snapshot: %v", err)
		}
		got, err := os.ReadFile(path)
		if err != nil || string(got) != bad {
			t.Fatalf("original: %s %v", got, err)
		}
	}
	must(t, os.Remove(path))
	must(t, os.Mkdir(path, 0700))
	if _, err := meta.ReadTools(log); !errors.Is(err, ErrMetadataUnavailable) || !errors.Is(err, os.ErrInvalid) {
		t.Fatalf("read error: %v", err)
	}
}

func TestForkStagesToolSnapshotWithMetadata(t *testing.T) {
	for _, store := range []interface {
		StageFork(context.Context, ForkContent) (ForkStage, error)
		LoadMetadata(string) (*Metadata, error)
	}{NewMemory(), openFileStore(t)} {
		fixture := forkFixture()
		fixture.Metadata.Tools = &[]string{"host.fetch"}
		fixture.ToolSnapshot = json.RawMessage(`{"catalog":{"host.fetch":{"name":"Fetch"}}}`)
		must(t, fixture.Metadata.StageTools(nil, fixture.ToolSnapshot))
		stage, err := store.StageFork(t.Context(), fixture)
		must(t, err)
		defer stage.Discard()
		log, err := stage.Publish(t.Context(), "child-tools")
		must(t, err)
		defer log.Seal()
		meta, err := store.LoadMetadata("child-tools")
		must(t, err)
		got, err := meta.ReadTools(log)
		must(t, err)
		if !bytes.Equal(got, fixture.ToolSnapshot) {
			t.Fatalf("child snapshot: %s", got)
		}
		if _, err := (Metadata{}).ReadTools(log); !errors.Is(err, ErrMetadataUnavailable) {
			t.Fatal(err)
		}
	}
}
