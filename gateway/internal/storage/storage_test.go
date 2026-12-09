package storage

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

type testStore interface {
	Name() string
	ClaimID(string) (string, error)
	ResolveID(string) (string, error)
	Exists(string) (bool, error)
	LoadMetadata(string) (*Metadata, error)
	SaveMetadata(string, Metadata) error
	OpenLog(string) (MessageLog, error)
	IsListedSession(string) (bool, error)
	ListSummaries() ([]Summary, error)
	ReadSummariesForIDs([]string) ([]Summary, error)
	WriteMedia(string, string, []byte) error
	ReadMedia(string, string) ([]byte, error)
	MediaExists(string, string) (bool, error)
	MediaPath(string, string) (string, error)
	WriteFile(string, string, []byte) (FileRef, error)
}

func openFileStore(t *testing.T) *FileStore {
	t.Helper()
	store, err := NewFile(filepath.Join(t.TempDir(), "sessions"))
	must(t, err)
	return store
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func appendRecord(t *testing.T, log MessageLog, raw string) {
	t.Helper()
	result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(raw)})
	if err != nil || result != Committed {
		t.Fatalf("append %s: %v, %v", raw, result, err)
	}
}

func readRecords(t *testing.T, log MessageLog) []string {
	t.Helper()
	var records []string
	must(t, log.Scan(func(row json.RawMessage) bool {
		records = append(records, string(row))
		return true
	}))
	return records
}

func writeAt(t *testing.T, path string, data []byte) {
	t.Helper()
	must(t, os.MkdirAll(filepath.Dir(path), 0o755))
	must(t, os.WriteFile(path, data, 0o600))
}

func TestStoreLifecycle(t *testing.T) {
	for _, store := range []testStore{openFileStore(t), NewMemory()} {
		t.Run(store.Name(), func(t *testing.T) {
			id := "Team-历史"
			claimed, err := store.ClaimID(id)
			must(t, err)
			if claimed != id {
				t.Fatal(claimed)
			}
			log, err := store.OpenLog(id)
			must(t, err)
			must(t, store.SaveMetadata(id, Metadata{}))
			exists, err := store.Exists(id)
			must(t, err)
			if exists {
				t.Fatal("empty metadata materialized a draft")
			}
			yolo := false
			tools := []string{}
			must(t, store.SaveMetadata(id, Metadata{Yolo: &yolo, Tools: &tools}))
			meta, err := store.LoadMetadata(id)
			must(t, err)
			if meta == nil || meta.Yolo == nil || *meta.Yolo || meta.Tools == nil || *meta.Tools == nil || len(*meta.Tools) != 0 {
				t.Fatalf("lost explicit overrides: %+v", meta)
			}
			listed, err := store.IsListedSession(id)
			must(t, err)
			if listed {
				t.Fatal("metadata without tags was listed")
			}
			must(t, store.SaveMetadata(id, Metadata{}))
			exists, err = store.Exists(id)
			must(t, err)
			if !exists {
				t.Fatal("cleared metadata disappeared")
			}
			const image = `{"role":"user","media":[{"id":"1"}]}`
			appendRecord(t, log, image)
			items, err := store.ReadSummariesForIDs([]string{id, id, "other"})
			must(t, err)
			if len(items) != 1 || items[0].FirstUserMessage == nil || *items[0].FirstUserMessage != "[image message]" {
				t.Fatalf("image summary = %+v", items)
			}
			title := strings.Repeat("界", 100)
			appendRecord(t, log, `{"role":"user","content":"`+title+`末"}`)
			items, err = store.ListSummaries()
			must(t, err)
			if len(items) != 1 || items[0].FirstUserMessage == nil || *items[0].FirstUserMessage != title {
				t.Fatalf("text summary = %+v", items)
			}
			must(t, log.WriteAux("pending_compact", json.RawMessage(`{"usage":null}`)))
			log.Seal()
			result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"stale":true}`)})
			if result != NotCommitted || !errors.Is(err, ErrSealed) {
				t.Fatalf("sealed append: %v, %v", result, err)
			}
			if err := log.DeleteAux("pending_compact"); !errors.Is(err, ErrSealed) {
				t.Fatal(err)
			}
			fresh, err := store.OpenLog(id)
			must(t, err)
			aux, err := fresh.ReadAux("pending_compact")
			must(t, err)
			if string(aux) != `{"usage":null}` {
				t.Fatal(string(aux))
			}
			must(t, fresh.DeleteAux("pending_compact"))
			must(t, fresh.DeleteAux("pending_compact"))
			appendRecord(t, fresh, `{"final":true}`)
		})
	}
}

func TestColdHistoryAndMetadata(t *testing.T) {
	store := openFileStore(t)
	id := "cold"
	dir := pathIn(store.root, id)
	large := `{"role":"event","payload":"` + strings.Repeat("x", 270_000) + `"}`
	history := "\n123\n{\"text\":\"\xff\"}\n{broken\n" + large + "\n{\"unicode\":\"\\ud800\"}\n{\"complete\":true}\n{\"tail\":"
	writeAt(t, pathIn(dir, historyFile), []byte(history))
	writeAt(t, pathIn(dir, metadataFile), []byte(`{"yolo":false,"max_turns":0,"tools":[],"usage":{"llm_calls":3},"tags":["a"],"tag_meta":{"a":{"added_at":"now"},"bad":7,"also_bad":{"added_at":7}},"future":true}`))
	writeAt(t, pathIn(dir, "pending_compact.json"), []byte(`[]`))
	cold, err := NewFile(store.root)
	must(t, err)
	log, err := cold.OpenLog(id)
	must(t, err)
	records := readRecords(t, log)
	if len(records) != 3 || records[0] != large || records[1] != `{"unicode":"\ud800"}` || records[2] != `{"complete":true}` {
		t.Fatalf("unexpected history (%d records)", len(records))
	}
	appendRecord(t, log, `{"new":true}`)
	if records := readRecords(t, log); len(records) != 4 || records[3] != `{"new":true}` {
		t.Fatalf("append after torn tail yielded %d records", len(records))
	}
	aux, err := log.ReadAux("pending_compact")
	must(t, err)
	if aux != nil {
		t.Fatal(string(aux))
	}
	if _, err := os.Stat(pathIn(dir, "pending_compact.json")); !errors.Is(err, fs.ErrNotExist) {
		t.Fatal("invalid aux still present")
	}
	meta, err := cold.LoadMetadata(id)
	must(t, err)
	if meta == nil || meta.Yolo == nil || *meta.Yolo || meta.MaxTurns == nil || *meta.MaxTurns != 0 ||
		meta.Tools == nil || len(*meta.Tools) != 0 || meta.Usage == nil || meta.Usage.LLMCalls != 3 || len(meta.TagMeta) != 1 {
		t.Fatalf("cold metadata = %+v", meta)
	}
	writeAt(t, pathIn(dir, metadataFile), []byte(`{"model_id":2,"tags":["x"]}`))
	meta, err = cold.LoadMetadata(id)
	must(t, err)
	if meta == nil || meta.ModelID != nil || len(meta.Tags) != 0 {
		t.Fatalf("corrupt metadata did not degrade: %+v", meta)
	}
}

func TestScanFixedPrefixAndSeal(t *testing.T) {
	for _, store := range []testStore{openFileStore(t), NewMemory()} {
		t.Run(store.Name(), func(t *testing.T) {
			log, err := store.OpenLog("snapshot")
			must(t, err)
			appendRecord(t, log, `{"a":1}`)
			appendRecord(t, log, `{"a":2}`)
			var values []string
			must(t, log.Scan(func(row json.RawMessage) bool {
				values = append(values, string(row))
				row[0] = '!'
				if len(values) == 1 {
					appendRecord(t, log, `{"a":3}`)
				}
				return true
			}))
			if fmt.Sprint(values) != `[{"a":1} {"a":2}]` || fmt.Sprint(readRecords(t, log)) != `[{"a":1} {"a":2} {"a":3}]` {
				t.Fatalf("scan did not freeze/copy records: %v", values)
			}
			result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"ok":1}`), json.RawMessage(`false`)})
			if result != NotCommitted || !errors.Is(err, ErrInvalidRecord) || len(readRecords(t, log)) != 3 {
				t.Fatalf("invalid append was partially committed: %v %v", result, err)
			}
		})
	}
}

func TestPathsAndConcurrentUploads(t *testing.T) {
	tmp := t.TempDir()
	real := filepath.Join(tmp, "real")
	must(t, os.MkdirAll(filepath.Join(real, "nested"), 0o755))
	must(t, os.Symlink(filepath.Join(real, "nested"), filepath.Join(tmp, "link")))
	store, err := NewFile(tmp + "/link/../sessions")
	must(t, err)
	for _, name := range []string{"", ".archive", "a..b", "a/b", `a\b`, "a\x00", "a\x7f", "\xff", strings.Repeat("界", 43)} {
		if _, err := store.ClaimID(name); !errors.Is(err, ErrInvalidName) {
			t.Fatalf("accepted id %q: %v", name, err)
		}
		if _, err := store.WriteFile("valid", name, nil); !errors.Is(err, ErrInvalidName) {
			t.Fatalf("accepted file name %q: %v", name, err)
		}
	}
	if _, err := os.Stat(filepath.Join(real, "sessions")); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("invalid names left a root: %v", err)
	}
	must(t, os.MkdirAll(filepath.Join(real, "sessions", "valid", filesDir, "notes.txt"), 0o755))
	var wg sync.WaitGroup
	for i := range 12 {
		wg.Go(func() {
			data := fmt.Appendf(nil, "bytes %d", i%3)
			ref, err := store.WriteFile("valid", "notes.txt", data)
			if err != nil {
				t.Error(err)
				return
			}
			read, err := os.ReadFile(ref.Path)
			if err != nil || !bytes.Equal(read, data) || !strings.Contains(ref.Path, "/link/../sessions/") {
				t.Errorf("wrong ref/data: %+v %q %v", ref, read, err)
			}
		})
	}
	wg.Wait()
	dir := filepath.Join(real, "sessions", "valid", filesDir)
	entries, err := os.ReadDir(dir)
	must(t, err)
	if len(entries) != 4 || entries[0].Name() != "notes-2.txt" || entries[2].Name() != "notes-4.txt" {
		t.Fatalf("idempotent upload entries: %v", entries)
	}
	before, err := os.Stat(filepath.Join(dir, "notes-2.txt"))
	must(t, err)
	data, err := os.ReadFile(filepath.Join(dir, "notes-2.txt"))
	must(t, err)
	ref, err := store.WriteFile("valid", "notes.txt", data)
	must(t, err)
	after, err := os.Stat(ref.Path)
	must(t, err)
	if ref.Name != "notes-2.txt" || !os.SameFile(before, after) || !before.ModTime().Equal(after.ModTime()) {
		t.Fatalf("same file changed: %+v", ref)
	}
}

func TestMediaAndMemoryFileBytes(t *testing.T) {
	const id = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
	for _, store := range []testStore{openFileStore(t), NewMemory()} {
		t.Run(store.Name(), func(t *testing.T) {
			if err := store.WriteMedia("s", id, []byte("bad")); err == nil {
				t.Fatal("accepted incorrect contents on first write")
			}
			if err := store.WriteMedia("s", strings.ToUpper(id), nil); !errors.Is(err, ErrInvalidName) {
				t.Fatal(err)
			}
			original := []byte("abc")
			must(t, store.WriteMedia("s", id, original))
			original[0] = 'd'
			must(t, store.WriteMedia("s", id, original))
			read, err := store.ReadMedia("s", id)
			must(t, err)
			if string(read) != "abc" {
				t.Fatal(string(read))
			}
			read[0] = 'd'
			read, err = store.ReadMedia("s", id)
			must(t, err)
			if string(read) != "abc" {
				t.Fatal(string(read))
			}
			if exists, err := store.MediaExists("other", id); err != nil || exists {
				t.Fatalf("media escaped session scope: %t %v", exists, err)
			}
			path, err := store.MediaPath("s", id)
			must(t, err)
			if (path == "") != (store.Name() == "memory") {
				t.Fatalf("unexpected path: %q", path)
			}
			file := []byte("abc")
			first, err := store.WriteFile("s", "x.tar.gz", file)
			must(t, err)
			file[0] = 'd'
			second, err := store.WriteFile("s", "x.tar.gz", file)
			must(t, err)
			duplicate, err := store.WriteFile("s", "x.tar.gz", file)
			must(t, err)
			if first.Name != "x.tar.gz" || second.Name != "x.tar-2.gz" || second != duplicate {
				t.Fatalf("upload results: %+v %+v %+v", first, second, duplicate)
			}
		})
	}
}

func TestArchiveMoveAndIndexHealing(t *testing.T) {
	store := openFileStore(t)
	empty, err := store.ListArchived()
	must(t, err)
	if len(empty) != 0 {
		t.Fatal(empty)
	}
	if _, err := os.Stat(store.root); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("read created root: %v", err)
	}
	archive := pathIn(store.root, archiveDir)
	index := pathIn(archive, archiveIndex)
	log, err := store.OpenLog("live")
	must(t, err)
	appendRecord(t, log, `{"role":"user","content":"title"}`)
	must(t, log.WriteAux("pending_compact", json.RawMessage(`{"x":true}`)))
	now := time.Date(2026, time.December, 9, 12, 3, 4, 123456000, time.Local)
	must(t, os.MkdirAll(index, 0o755)) // The move succeeds even if index publication fails.
	must(t, store.Archive("live", now))
	if _, err := os.Stat(pathIn(store.root, "live")); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("archive left live dir: %v", err)
	}
	if err := log.WriteAux("pending_compact", json.RawMessage(`{}`)); !errors.Is(err, ErrArchived) {
		t.Fatal(err)
	}
	must(t, os.Remove(index))
	adopted := pathIn(archive, "adopted")
	writeAt(t, pathIn(adopted, metadataFile), []byte(`{"session_name":"tracked by tags","tags":["keep"]}`))
	writeAt(t, pathIn(pathIn(archive, "draft"), metadataFile), []byte(`{"session_name":"unlisted"}`))
	writeAt(t, index, []byte(`{"sessions":[{"id":"missing"}, {"id":"live","name":8}, {"id":"../bad"}]}`))
	entries, err := store.ListArchived()
	must(t, err)
	if len(entries) != 2 || entries[0].ID != "adopted" || entries[1].ID != "live" || entries[1].ArchivedAt != nil || entries[1].Name == nil || *entries[1].Name != "title" {
		t.Fatalf("healed entries: %+v", entries)
	}
	data, err := os.ReadFile(index)
	must(t, err)
	if bytes.Contains(data, []byte("missing")) || !bytes.Contains(data, []byte("tracked by tags")) {
		t.Fatal(string(data))
	}
	must(t, store.Unarchive("live"))
	if _, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"late":true}`)}); !errors.Is(err, ErrSealed) {
		t.Fatal(err)
	}
	fresh, err := store.OpenLog("live")
	must(t, err)
	if records := readRecords(t, fresh); len(records) != 1 || records[0] != `{"role":"user","content":"title"}` {
		t.Fatal(records)
	}
	if aux, err := fresh.ReadAux("pending_compact"); err != nil || string(aux) != `{"x":true}` {
		t.Fatalf("moved aux: %s %v", aux, err)
	}
	batch := store.ArchiveBatch([]string{"missing", "live", "live"}, now)
	if !errors.Is(batch[0], fs.ErrNotExist) || batch[1] != nil || !errors.Is(batch[2], fs.ErrNotExist) {
		t.Fatalf("batch results: %v", batch)
	}
	entries, err = store.ListArchived()
	must(t, err)
	if len(entries) != 2 || entries[1].ArchivedAt == nil || *entries[1].ArchivedAt != "2026-12-09T12:03:04.123456" {
		t.Fatalf("batch archived entries: %+v", entries)
	}
	must(t, os.Mkdir(pathIn(store.root, "live"), 0o755))
	if err := store.Unarchive("live"); !errors.Is(err, ErrArchiveConflict) {
		t.Fatal(err)
	}
	if err := store.Archive("live", now); !errors.Is(err, ErrArchiveConflict) {
		t.Fatal(err)
	}
}

func TestDiskAliasesUseTheStoredName(t *testing.T) {
	store := openFileStore(t)
	id, err := store.ClaimID("Team")
	must(t, err)
	if id != "Team" {
		t.Fatal(id)
	}
	alias, err := store.ResolveID("team")
	must(t, err)
	_, nativeErr := os.Stat(pathIn(store.root, "team"))
	if errors.Is(nativeErr, fs.ErrNotExist) {
		if alias != "" {
			t.Fatal(alias)
		}
		claimed, err := store.ClaimID("team")
		must(t, err)
		if claimed != "team" {
			t.Fatal(claimed)
		}
		return
	}
	must(t, nativeErr)
	if alias != "Team" {
		t.Fatal(alias)
	}
	claim, err := store.ClaimID("TEAM")
	must(t, err)
	if claim != "Team" {
		t.Fatal(claim)
	}
	log, err := store.OpenLog("team")
	must(t, err)
	appendRecord(t, log, `{"role":"user","content":"hello"}`)
	items, err := store.ReadSummariesForIDs([]string{"team"})
	must(t, err)
	if len(items) != 0 {
		t.Fatal("noncanonical ID matched listing")
	}
	first, err := store.WriteFile("Team", "Notes.txt", []byte("a"))
	must(t, err)
	aliasFile, err := store.WriteFile("team", "notes.txt", []byte("a"))
	must(t, err)
	if first != aliasFile || first.Name != "Notes.txt" {
		t.Fatalf("upload alias changed reference: %+v %+v", first, aliasFile)
	}
	must(t, store.Archive("TEAM", time.Now()))
	restored, err := store.ResolveArchivedID("team")
	must(t, err)
	if restored != "Team" {
		t.Fatal(restored)
	}
	must(t, store.Unarchive("team"))
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{}`)}); result != NotCommitted || !errors.Is(err, ErrSealed) {
		t.Fatalf("aliased stale log wrote after restore: %v %v", result, err)
	}
}
