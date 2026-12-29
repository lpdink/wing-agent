package storage

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"slices"
	"sync"
	"syscall"
	"testing"
	"time"
)

func TestDiskDirectoryNameAcrossBatches(t *testing.T) {
	root := t.TempDir()
	for i := range 257 {
		must(t, os.Mkdir(pathIn(root, fmt.Sprintf("entry-%03d", i)), 0o755))
	}
	dir, err := os.Open(root)
	must(t, err)
	names, err := dir.Readdirnames(-1)
	must(t, err)
	must(t, dir.Close())
	for _, position := range []int{0, 127, 128, 255, 256} {
		id := names[position]
		if got, err := diskName(root, id, fs.ModeDir); got != id || err != nil {
			t.Fatalf("exact lookup at %d = %q, %v, want %q", position, got, err, id)
		}
	}

	// A dot component forces the inode fallback on case-sensitive volumes.
	if got, err := diskName(root, "./"+names[128], fs.ModeDir); got != names[128] || err != nil {
		t.Fatalf("alias lookup = %q, %v, want %q", got, err, names[128])
	}
	must(t, os.Mkdir(pathIn(root, ".reserved"), 0o755))
	writeAt(t, pathIn(root, "not-a-directory"), nil)
	must(t, os.Symlink(names[128], pathIn(root, "linked-directory")))
	for _, name := range []string{"./.reserved", "not-a-directory", "linked-directory", "absent"} {
		if got, err := diskName(root, name, fs.ModeDir); got != "" || err != nil {
			t.Fatalf("lookup of unusable directory %q = %q, %v", name, got, err)
		}
	}
	if got, err := exactDirectoryName(pathIn(root, "not-a-directory"), names[128]); got != "" || !errors.Is(err, syscall.ENOTDIR) {
		t.Fatalf("directory replaced by file = %q, %v", got, err)
	}
}

func TestDiskNamePrefersExactNameThenFirstValidHardLink(t *testing.T) {
	root := t.TempDir()
	writeAt(t, pathIn(root, "Zulu"), nil)
	for _, name := range []string{"Beta", "Alpha", ".hidden"} {
		must(t, os.Link(pathIn(root, "Zulu"), pathIn(root, name)))
	}
	must(t, os.Symlink("Zulu", pathIn(root, "0-link")))
	for _, tc := range []struct{ name, want string }{{"Zulu", "Zulu"}, {"./Zulu", "Alpha"}} {
		if got, err := diskName(root, tc.name, 0); got != tc.want || err != nil {
			t.Fatalf("lookup %q = %q, %v, want %q", tc.name, got, err, tc.want)
		}
	}
}

func TestArchiveWaitsForAppendAfterDirectoryLookup(t *testing.T) {
	store := openFileStore(t)
	const id, first, next = "Live-Session", `{"role":"user","content":"first"}`, `{"role":"user","content":"next"}`
	log, err := store.OpenLog(id)
	must(t, err)
	appendRecord(t, log, first)

	syncHistory := store.syncAppendHistory
	entered := make(chan struct{})
	paused := make(chan struct{})
	release := sync.OnceFunc(func() { close(paused) })
	defer release()
	store.syncAppendHistory = func(file *os.File) error {
		close(entered)
		<-paused
		return syncHistory(file)
	}
	appendDone := make(chan error, 1)
	go func() {
		result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(next)})
		if result != Committed || err != nil {
			err = fmt.Errorf("append = %v, %v", result, err)
		}
		appendDone <- err
	}()
	select {
	case <-entered:
	case err := <-appendDone:
		t.Fatalf("append did not reach sync: %v", err)
	}

	archiveDone := make(chan error, 1)
	go func() { archiveDone <- store.Archive(id, time.Now()) }()
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	ticker := time.NewTicker(time.Millisecond)
	defer ticker.Stop()
	for store.layout.TryRLock() {
		store.layout.RUnlock()
		select {
		case err := <-archiveDone:
			t.Fatalf("archive completed during append: %v", err)
		case <-ctx.Done():
			t.Fatalf("archive did not wait for the layout lock: %v", ctx.Err())
		case <-ticker.C:
		}
	}
	release()
	must(t, <-appendDone)
	must(t, <-archiveDone)
	store.syncAppendHistory = syncHistory
	if live, err := store.ResolveID(id); live != "" || err != nil {
		t.Fatalf("live ID after archive = %q, %v", live, err)
	}
	if archived, err := store.ResolveArchivedID(id); archived != id || err != nil {
		t.Fatalf("archived ID = %q, %v", archived, err)
	}
	must(t, store.Unarchive(id))
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(next)}); result != NotCommitted || !errors.Is(err, ErrSealed) {
		t.Fatalf("stale append after restore = %v, %v", result, err)
	}
	restored, err := store.OpenLog(id)
	must(t, err)
	if got := readRecords(t, restored); !slices.Equal(got, []string{first, next}) {
		t.Fatalf("restored history = %v", got)
	}
}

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
	for _, ids := range [][]string{nil, {id, "ordinary-file", "disappeared", "Healthy", "healthy"}} {
		rows, err := store.ReadSummaries(t.Context(), ids)
		must(t, err)
		if len(rows) != 1 || rows[0].ID != "Healthy" || rows[0].FirstUserMessage == nil || *rows[0].FirstUserMessage != "Healthy title" {
			t.Fatalf("list did not isolate unusable entries or recover the title: %+v", rows)
		}
	}
	if rows, err := store.ReadSummaries(t.Context(), []string{"healthy"}); len(rows) != 0 || err != nil {
		t.Fatalf("single-row read opened a filesystem alias: %+v %v", rows, err)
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

func TestMediaDirectoryOccupiedByFile(t *testing.T) {
	store := openFileStore(t)
	const id = "media-failure"
	const key = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
	path := pathIn(pathIn(store.root, id), mediaDir)
	original := []byte("preserve this file")
	writeAt(t, path, original)
	if err := store.WriteMedia(id, key, []byte("abc")); !errors.Is(err, syscall.ENOTDIR) {
		t.Fatalf("occupied media directory: %v", err)
	}
	assertHistoryBytes(t, path, original)
	must(t, os.Remove(path))
	must(t, store.WriteMedia(id, key, []byte("abc")))
	assertHistoryBytes(t, pathIn(path, key), []byte("abc"))
}

func TestMediaReuseRequiresIntactReadableBytes(t *testing.T) {
	const key = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
	for _, tc := range []struct {
		name, existing string
		deny           string
	}{
		{"truncated", "ab", ""},
		{"same size different bytes", "xyz", ""},
		{"unreadable", "abc", "file"},
		{"unsearchable directory", "abc", "dir"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if tc.deny != "" && os.Geteuid() == 0 {
				t.Skip("requires ordinary file permissions")
			}
			store := openFileStore(t)
			dir := pathIn(pathIn(store.root, "session"), mediaDir)
			path := pathIn(dir, key)
			writeAt(t, path, []byte(tc.existing))
			denied := path
			if tc.deny == "dir" {
				denied = dir
			}
			if tc.deny != "" {
				must(t, os.Chmod(denied, 0))
			}
			err := store.WriteMedia("session", key, []byte("abc"))
			if tc.deny != "" {
				must(t, os.Chmod(denied, 0o700))
			}
			if err == nil || tc.deny != "" && !errors.Is(err, fs.ErrPermission) {
				t.Fatalf("unexpected reuse result: %v", err)
			}
			got, err := os.ReadFile(path)
			must(t, err)
			if string(got) != tc.existing {
				t.Fatalf("damaged original was replaced: %q", got)
			}
		})
	}
}
