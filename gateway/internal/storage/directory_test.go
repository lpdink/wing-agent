package storage

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestLoopDirectoryEntryRejectsClaimAndSkipsListings(t *testing.T) {
	store := openFileStore(t)
	must(t, os.MkdirAll(store.root, 0o755))
	const id = "loop-key"
	loop := pathIn(store.root, id)
	must(t, os.Symlink(id, loop))
	resolved, err := store.ResolveID(id)
	must(t, err)
	if resolved != "" {
		t.Fatalf("loop resolved as a session: %q", resolved)
	}
	if claimed, err := store.ClaimID(id); claimed != "" || !errors.Is(err, fs.ErrExist) {
		t.Fatalf("loop claim = %q, %v", claimed, err)
	}
	log, err := store.OpenLog(id)
	must(t, err)
	if exists, err := store.Exists(id); err != nil || exists {
		t.Fatalf("draft appeared to exist: %t %v", exists, err)
	}
	if raw := readRecords(t, log); len(raw) != 0 {
		t.Fatal(raw)
	}
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"role":"user","content":"blocked"}`)}); result != NotCommitted || !errors.Is(err, fs.ErrExist) {
		t.Fatalf("loop write did not fail at materialization: %v %v", result, err)
	}
	link, err := os.Readlink(loop)
	must(t, err)
	if link != id {
		t.Fatalf("claim or write replaced loop: %q", link)
	}
	writeAt(t, pathIn(store.root, "ordinary-file"), nil)
	good, err := store.OpenLog("Healthy")
	must(t, err)
	appendRecord(t, good, `{"role":"user","content":"Healthy title"}`)
	blank := ""
	must(t, store.SaveMetadata("Healthy", Metadata{SessionName: &blank}))
	for _, list := range []func() ([]Summary, error){store.ListSummaries, func() ([]Summary, error) {
		return store.ReadSummariesForIDs([]string{id, "ordinary-file", "disappeared", "Healthy", "healthy"})
	}} {
		rows, err := list()
		must(t, err)
		if len(rows) != 1 || rows[0].ID != "Healthy" || rows[0].FirstUserMessage == nil || *rows[0].FirstUserMessage != "Healthy title" {
			t.Fatalf("list did not isolate unusable entries or recover the title: %+v", rows)
		}
	}
	if row, err := store.ReadSummary("healthy"); row != nil || err != nil {
		t.Fatalf("single-row read opened a filesystem alias: %+v %v", row, err)
	}
}

func TestSessionAndArchiveDirectoryLinksDoNotRedirectIO(t *testing.T) {
	store := openFileStore(t)
	outside := t.TempDir()
	writeAt(t, filepath.Join(outside, historyFile), []byte(`{"role":"user","content":"outside"}`+"\n"))
	writeAt(t, filepath.Join(outside, metadataFile), []byte(`{"session_name":"outside"}`))
	writeAt(t, filepath.Join(outside, "pending_compact.json"), []byte(`{"outside":true}`))
	must(t, os.MkdirAll(store.root, 0o755))
	const id = "redirected"
	must(t, os.Symlink(outside, pathIn(store.root, id)))
	if real, err := store.ResolveID(id); real != "" || err != nil {
		t.Fatalf("followed an unowned session link: %q %v", real, err)
	}
	if claimed, err := store.ClaimID(id); claimed != "" || !errors.Is(err, fs.ErrExist) {
		t.Fatalf("symlink claim = %q, %v", claimed, err)
	}
	log, err := store.OpenLog(id)
	must(t, err)
	if raw := readRecords(t, log); len(raw) != 0 {
		t.Fatal(raw)
	}
	if meta, err := store.LoadMetadata(id); meta != nil || err != nil {
		t.Fatalf("read outside metadata: %+v %v", meta, err)
	}
	if aux, err := log.ReadAux("pending_compact"); aux != nil || err != nil {
		t.Fatalf("read outside aux: %s %v", aux, err)
	}
	must(t, log.DeleteAux("pending_compact"))
	must(t, store.SaveMetadata(id, Metadata{}))
	name := "overwritten"
	if err := store.SaveMetadata(id, Metadata{SessionName: &name}); !errors.Is(err, fs.ErrExist) {
		t.Fatalf("late materialization did not refuse link: %v", err)
	}
	if err := log.WriteAux("pending_compact", json.RawMessage(`{}`)); !errors.Is(err, fs.ErrExist) {
		t.Fatalf("aux write did not refuse link: %v", err)
	}
	mediaID := "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
	writeAt(t, filepath.Join(outside, mediaDir, mediaID), []byte("abc"))
	if data, err := store.ReadMedia(id, mediaID); data != nil || err != nil {
		t.Fatalf("resolved outside media: %q %v", data, err)
	}
	if err := store.WriteMedia(id, mediaID, []byte("abc")); !errors.Is(err, fs.ErrExist) {
		t.Fatalf("media write did not refuse link: %v", err)
	}
	if _, err := store.WriteFile(id, "report.txt", []byte("outside")); !errors.Is(err, fs.ErrExist) {
		t.Fatalf("upload did not refuse link: %v", err)
	}
	for file, want := range map[string]string{metadataFile: `{"session_name":"outside"}`, "pending_compact.json": `{"outside":true}`} {
		data, err := os.ReadFile(filepath.Join(outside, file))
		must(t, err)
		if string(data) != want {
			t.Fatalf("blocked write changed %s: %q", file, data)
		}
	}
	archiveRoot := pathIn(store.root, archiveDir)
	must(t, os.Mkdir(archiveRoot, 0o755))
	archivedLink := pathIn(archiveRoot, id)
	must(t, os.Symlink(outside, archivedLink))
	if meta, err := store.LoadCanonicalArchivedMetadata(id); meta != nil || err != nil {
		t.Fatalf("direct lookup followed an archived session link: %+v %v", meta, err)
	}
	must(t, os.Remove(archivedLink))
	must(t, os.Remove(archiveRoot))
	if err := store.Archive(id, time.Now()); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("archived a linked session: %v", err)
	}
	must(t, os.Symlink(outside, pathIn(store.root, archiveDir)))
	writeAt(t, filepath.Join(outside, "archived-key", historyFile), nil)
	if real, err := store.ResolveArchivedID("archived-key"); real != "" || err != nil {
		t.Fatalf("followed archive root link: %q %v", real, err)
	}
	if meta, err := store.LoadCanonicalArchivedMetadata("archived-key"); meta != nil || err != nil {
		t.Fatalf("direct lookup followed the archive root link: %+v %v", meta, err)
	}
	if entries, err := store.ListArchived(); len(entries) != 0 || err != nil {
		t.Fatalf("listed archive root link: %v %v", entries, err)
	}
	live, err := store.OpenLog("safe")
	must(t, err)
	appendRecord(t, live, `{"role":"user","content":"safe"}`)
	if err := store.Archive("safe", time.Now()); !errors.Is(err, fs.ErrExist) {
		t.Fatalf("archive write did not refuse redirect: %v", err)
	}
}

func TestLoadCanonicalArchivedMetadataUsesDirectLookup(t *testing.T) {
	store := openFileStore(t)
	if meta, err := store.LoadCanonicalArchivedMetadata("missing"); meta != nil || err != nil {
		t.Fatalf("missing archive metadata: %+v, %v", meta, err)
	}
	if _, err := store.LoadCanonicalArchivedMetadata("../escape"); !errors.Is(err, ErrInvalidName) {
		t.Fatalf("invalid archive ID accepted: %v", err)
	}
	root := pathIn(store.root, archiveDir)
	writeAt(t, pathIn(pathIn(root, "Stored-Session"), metadataFile), []byte(`{"parent_session_id":"parent","tags":["listed"]}`))
	writeAt(t, pathIn(pathIn(root, "no-metadata"), historyFile), nil)
	entries, err := store.ListArchived()
	must(t, err)
	if len(entries) != 2 || entries[0].ID != "Stored-Session" {
		t.Fatalf("unexpected canonical entries: %+v", entries)
	}

	// Search permission permits access by known name without allowing ReadDir.
	must(t, os.Chmod(root, 0o111))
	defer func() { must(t, os.Chmod(root, 0o755)) }()
	meta, err := store.LoadCanonicalArchivedMetadata(entries[0].ID)
	must(t, err)
	if meta == nil || meta.ParentSessionID == nil || *meta.ParentSessionID != "parent" {
		t.Fatalf("canonical lookup did not read metadata: %+v", meta)
	}
	if _, err := os.ReadDir(root); errors.Is(err, fs.ErrPermission) {
		if _, err := store.LoadArchivedMetadata(entries[0].ID); !errors.Is(err, fs.ErrPermission) {
			t.Fatalf("expected alias-resolving lookup to need enumeration: %v", err)
		}
	}
	if meta, err := store.LoadCanonicalArchivedMetadata("no-metadata"); meta != nil || err != nil {
		t.Fatalf("missing metadata file: %+v, %v", meta, err)
	}
}
