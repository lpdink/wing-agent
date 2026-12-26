package storage

import (
	"bytes"
	"context"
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
	ReadSummaries(context.Context, []string) ([]Summary, error)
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
			items, err := store.ReadSummaries(t.Context(), []string{id, id, "other"})
			must(t, err)
			if len(items) != 1 || items[0].FirstUserMessage == nil || *items[0].FirstUserMessage != "[image message]" {
				t.Fatalf("image summary = %+v", items)
			}
			title := strings.Repeat("界", 100)
			appendRecord(t, log, `{"role":"user","content":"`+title+`末"}`)
			items, err = store.ReadSummaries(t.Context(), nil)
			must(t, err)
			if len(items) != 1 || items[0].FirstUserMessage == nil || *items[0].FirstUserMessage != title {
				t.Fatalf("text summary = %+v", items)
			}
			items, err = store.ReadSummaries(t.Context(), []string{})
			must(t, err)
			if items == nil || len(items) != 0 {
				t.Fatalf("empty selection summary = %#v", items)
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
	writeAt(t, pathIn(pathIn(archive, "draft"), metadataFile), []byte(`{"workspace":"/unlisted"}`))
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
	items, err := store.ReadSummaries(t.Context(), []string{"team"})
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

func TestArchiveRejectsStaleIndexAfterFailedRearchivePublication(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog("moving")
	must(t, err)
	appendRecord(t, log, `{"role":"user","content":"archive title"}`)
	first := "old name"
	must(t, store.SaveMetadata("moving", Metadata{SessionName: &first}))
	must(t, store.Archive("moving", time.Now().Add(-time.Hour)))
	if _, err := store.OpenLog("moving"); !errors.Is(err, ErrArchived) {
		t.Fatalf("archived directory issued a live log handle: %v", err)
	}
	index := pathIn(pathIn(store.root, archiveDir), archiveIndex)
	staleIndex, err := os.ReadFile(index)
	must(t, err)
	storageFault := errors.New("index publication blocked")
	store.writeArchiveIndex = func(string, []byte) error { return storageFault }
	must(t, store.Unarchive("moving"))
	newName := "new name"
	must(t, store.SaveMetadata("moving", Metadata{SessionName: &newName}))
	must(t, store.Archive("moving", time.Now()))
	after, err := os.ReadFile(index)
	must(t, err)
	if !bytes.Equal(staleIndex, after) {
		t.Fatal("fault injection replaced the stale readable index")
	}
	cold, err := NewFile(store.root)
	must(t, err)
	entries, err := cold.ListArchived()
	must(t, err)
	if len(entries) != 1 || entries[0].Name == nil || *entries[0].Name != newName || entries[0].ArchivedAt != nil {
		t.Fatalf("cold store trusted stale archive instance: %+v", entries)
	}
	must(t, cold.Unarchive("moving"))
	fresh, err := cold.OpenLog("moving")
	must(t, err)
	must(t, fresh.WriteAux("pending_compact", json.RawMessage(`{"fresh":true}`)))
}

func TestArchiveRejectsInvalidTagElements(t *testing.T) {
	store := openFileStore(t)
	archive := pathIn(store.root, archiveDir)
	writeAt(t, pathIn(pathIn(archive, "bad-index"), metadataFile), []byte(`{"session_name":"from-directory","tags":["keep"]}`))
	writeAt(t, pathIn(archive, archiveIndex), []byte(`{"sessions":[{"id":"bad-index","name":"stale","tags":[null]}]}`))
	entries, err := store.ListArchived()
	must(t, err)
	if len(entries) != 1 || entries[0].Name == nil || *entries[0].Name != "from-directory" || fmt.Sprint(entries[0].Tags) != "[keep]" {
		t.Fatalf("did not adopt directory after bad tags: %+v", entries)
	}
}

func TestAuxUnreadablePayloadAllowsColdOpen(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog("cold")
	must(t, err)
	aux := pathIn(pathIn(store.root, "cold"), "pending_compact.json")
	must(t, os.MkdirAll(aux, 0o755))
	if raw, err := log.ReadAux("pending_compact"); raw != nil || err != nil {
		t.Fatalf("unreadable aux affected cold open: %s %v", raw, err)
	}
	if info, err := os.Stat(aux); err != nil || !info.IsDir() {
		t.Fatalf("aux cleanup deleted directory: %v", err)
	}
	must(t, os.Remove(aux))
	writeAt(t, aux, []byte("broken"))
	log.Seal()
	if raw, err := log.ReadAux("pending_compact"); raw != nil || err != nil {
		t.Fatalf("sealed log read corrupt aux: %s %v", raw, err)
	}
	if _, err := os.Stat(aux); err != nil {
		t.Fatalf("sealed log cleaned up aux: %v", err)
	}
}

func TestBackendCapabilitiesAndMissingData(t *testing.T) {
	file := openFileStore(t)
	memory := NewMemory()
	if !file.Durable() || !file.Archivable() || memory.Durable() || memory.Archivable() {
		t.Fatal("unexpected backend capabilities")
	}
	if resolved, err := memory.ResolveID("draft"); err != nil || resolved != "" {
		t.Fatalf("unopened memory draft: %q %v", resolved, err)
	}
	log, err := memory.OpenLog("draft")
	must(t, err)
	if resolved, err := memory.ResolveID("draft"); err != nil || resolved != "draft" {
		t.Fatalf("opened memory draft: %q %v", resolved, err)
	}
	if recovering, err := memory.RequiresRecovery("draft"); err != nil || recovering {
		t.Fatalf("memory log recovery: %t %v", recovering, err)
	}
	if archived, err := memory.ResolveArchivedID("draft"); err != nil || archived != "" {
		t.Fatalf("memory archive resolution: %q %v", archived, err)
	}
	if meta, err := memory.LoadArchivedMetadata("draft"); meta != nil || err != nil {
		t.Fatalf("memory archive metadata: %v %v", meta, err)
	}
	for _, err := range []error{memory.Archive("draft", time.Now()), memory.Unarchive("draft")} {
		if !errors.Is(err, ErrArchiveUnsupported) {
			t.Fatal(err)
		}
	}
	if _, err := memory.ListArchived(); !errors.Is(err, ErrArchiveUnsupported) {
		t.Fatal(err)
	}
	batch := memory.ArchiveBatch([]string{"draft", "../escape"}, time.Now())
	if len(batch) != 2 || !errors.Is(batch[0], ErrArchiveUnsupported) || !errors.Is(batch[1], ErrInvalidName) {
		t.Fatal(batch)
	}
	if err := log.WriteAux("metadata", json.RawMessage(`{}`)); !errors.Is(err, ErrInvalidName) {
		t.Fatal(err)
	}
	if err := log.WriteAux("pending_compact", json.RawMessage(`null`)); !errors.Is(err, ErrInvalidRecord) {
		t.Fatal(err)
	}
	fileLog, err := file.OpenLog("cold")
	must(t, err)
	appendRecord(t, fileLog, `{"role":"user","content":"found"}`)
	name := "frozen metadata"
	must(t, file.SaveMetadata("cold", Metadata{SessionName: &name}))
	must(t, file.Archive("cold", time.Now()))
	meta, err := file.LoadArchivedMetadata("cold")
	must(t, err)
	if meta == nil || meta.SessionName == nil || *meta.SessionName != name {
		t.Fatalf("archive metadata: %+v", meta)
	}
	missing, err := file.LoadArchivedMetadata("missing")
	must(t, err)
	if missing != nil {
		t.Fatalf("missing archived metadata: %+v", missing)
	}
}

func TestFileClaimsAndAtomicMetadataUnderBlockedPaths(t *testing.T) {
	base := t.TempDir()
	t.Chdir(base)
	store, err := NewFile("sessions")
	must(t, err)
	if _, err := NewFile(""); err == nil {
		t.Fatal("empty root accepted")
	}
	blocked := pathIn(store.root, "blocker")
	writeAt(t, blocked, []byte("ordinary file"))
	if claimed, err := store.ClaimID("blocker"); claimed != "" || !errors.Is(err, fs.ErrExist) {
		t.Fatalf("nondirectory claim = %q, %v", claimed, err)
	}
	name := "new title"
	if err := store.SaveMetadata("blocker", Metadata{SessionName: &name}); err == nil {
		t.Fatal("materialization accepted a nondirectory")
	}
	path := pathIn(pathIn(store.root, "safe"), metadataFile)
	writeAt(t, path, []byte(`{}`))
	must(t, os.Chmod(path, 0o640))
	must(t, store.SaveMetadata("safe", Metadata{SessionName: &name}))
	info, err := os.Stat(path)
	must(t, err)
	if info.Mode().Perm() != 0o640 {
		t.Fatal(info.Mode())
	}
	archive := pathIn(store.root, archiveDir)
	writeAt(t, archive, []byte("ordinary file"))
	if _, err := store.ResolveArchivedID("safe"); err != nil {
		t.Fatalf("blocker should not announce a session: %v", err)
	}
	if err := store.Archive("safe", time.Now()); err == nil {
		t.Fatal("moved to a nondirectory archive")
	}
	if entries, err := store.ListArchived(); err != nil || len(entries) != 0 {
		t.Fatalf("nondirectory archive should list nothing: %v %v", entries, err)
	}
	meta, err := store.LoadMetadata("safe")
	must(t, err)
	if meta == nil || meta.SessionName == nil || *meta.SessionName != name {
		t.Fatalf("failed move changed metadata: %+v", meta)
	}
}

func TestWriteFileRequiresAnExistingSessionDirectory(t *testing.T) {
	store := openFileStore(t)
	const id = "missing"
	name := "report.txt"
	data := []byte("upload")
	if _, err := store.WriteFile(id, name, data); !errors.Is(err, ErrSessionDirMissing) {
		t.Fatalf("wrote bytes without a session directory: %v", err)
	}
	assertAbsent(t, pathIn(store.root, id))
	_, err := store.ClaimID(id)
	must(t, err)
	file, err := store.WriteFile(id, name, data)
	must(t, err)
	must(t, store.Archive(id, time.Now()))
	if _, err := store.WriteFile(id, name, []byte("late")); !errors.Is(err, ErrArchived) {
		t.Fatalf("late upload did not preserve archive status: %v", err)
	}
	assertAbsent(t, pathIn(store.root, id))
	must(t, store.Unarchive(id))
	assertHistoryBytes(t, file.Path, data)
}
