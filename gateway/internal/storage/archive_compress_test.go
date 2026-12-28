package storage

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"strings"
	"sync"
	"testing"
	"time"
)

func packedBytes(t *testing.T, plain []byte) []byte {
	t.Helper()
	var compressed bytes.Buffer
	writer := gzip.NewWriter(&compressed)
	_, err := writer.Write(plain)
	must(t, err)
	must(t, writer.Close())
	return compressed.Bytes()
}

func assertHistoryBytes(t *testing.T, path string, want []byte) {
	t.Helper()
	got, err := os.ReadFile(path)
	if err != nil || !bytes.Equal(got, want) {
		t.Fatalf("history %s: %d bytes, want %d: %v", path, len(got), len(want), err)
	}
}

func assertAbsent(t *testing.T, path string) {
	t.Helper()
	if _, err := os.Lstat(path); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("expected %s to be absent: %v", path, err)
	}
}

func TestCompressArchiveRestoresExactBytesAndKeepsIndexedTime(t *testing.T) {
	store := openFileStore(t)
	archive := pathIn(store.root, archiveDir)
	plain := []byte("{\"role\": \"user\", \"content\": \"  résumé    line\"}\n" +
		`{"role": "assistant", "content": "` + strings.Repeat("好", archiveMinBytes) + `"}`)
	stamp := time.Date(2026, time.December, 26, 12, 0, 0, 0, time.Local)
	for _, id := range []string{"a", "b", "short"} {
		data := plain
		if id == "short" {
			data = []byte("{}\n")
		}
		writeAt(t, pathIn(pathIn(store.root, id), historyFile), data)
		must(t, store.Archive(id, stamp))
	}

	n, err := store.CompressArchived(t.Context(), 1)
	must(t, err)
	if n != 1 {
		t.Fatalf("compressed %d sessions with a one-file budget", n)
	}
	dir := pathIn(archive, "a")
	assertAbsent(t, pathIn(dir, historyFile))
	assertHistoryBytes(t, pathIn(pathIn(archive, "b"), historyFile), plain)
	assertHistoryBytes(t, pathIn(pathIn(archive, "short"), historyFile), []byte("{}\n"))
	cold, err := NewFile(store.root)
	must(t, err)
	rows, err := cold.ListArchived()
	must(t, err)
	if rows[0].Name == nil || *rows[0].Name != "résumé line" || rows[0].ArchivedAt == nil || *rows[0].ArchivedAt != "2026-12-26T12:00:00" {
		t.Fatalf("compressed archive changed its index projection: %+v", rows[0])
	}
	must(t, os.Remove(pathIn(archive, archiveIndex)))
	rows, err = cold.ListArchived()
	must(t, err)
	if rows[0].Name == nil || *rows[0].Name != "résumé line" || rows[0].ArchivedAt != nil {
		t.Fatalf("rebuilt index: %+v", rows[0])
	}
	must(t, cold.Unarchive("a"))
	live := pathIn(store.root, "a")
	assertHistoryBytes(t, pathIn(live, historyFile), plain)
	assertAbsent(t, pathIn(live, historyGzip))
	log, err := cold.OpenLog("a")
	must(t, err)
	appendRecord(t, log, `{"role":"user","content":"continued"}`)
	if records := readRecords(t, log); len(records) != 3 || records[2] != `{"role":"user","content":"continued"}` {
		t.Fatalf("append after a final record without newline found %d records", len(records))
	}
}

func TestArchiveDualFormsAndCorruptGzip(t *testing.T) {
	store := openFileStore(t)
	corruptions := 0
	store.ObserveErrors(func(kind string) {
		if kind != "archive_corrupt" {
			t.Errorf("unexpected store error %s", kind)
		}
		corruptions++
	})
	root := pathIn(store.root, archiveDir)
	plain := []byte("{\"role\":\"user\",\"content\":\"usable title\"}\n")
	packed := packedBytes(t, plain)
	corrupt := bytes.Clone(packed)
	corrupt[len(corrupt)-8] ^= 1
	for _, tc := range []struct {
		id            string
		plain, packed []byte
	}{
		{"same", plain, packed},
		{"foreign", []byte(`{"role":"user","content":"different"}`), packed},
		{"corrupt", nil, corrupt},
	} {
		dir := pathIn(root, tc.id)
		if tc.plain != nil {
			writeAt(t, pathIn(dir, historyFile), tc.plain)
		}
		writeAt(t, pathIn(dir, historyGzip), tc.packed)
	}
	if n, err := store.CompressArchived(t.Context(), ArchiveCompressLimit); n != 0 || err != nil {
		t.Fatalf("healing existing dual forms: %d, %v", n, err)
	}
	assertAbsent(t, pathIn(pathIn(root, "same"), historyFile))
	assertHistoryBytes(t, pathIn(pathIn(root, "foreign"), historyGzip), packed)
	rows, err := store.ListArchived()
	must(t, err)
	if len(rows) != 3 || rows[0].ID != "corrupt" || rows[0].Name != nil || rows[1].Name == nil || *rows[1].Name != "different" {
		t.Fatalf("archive titles did not respect corruption and plain priority: %+v", rows)
	}
	bad := pathIn(root, "corrupt")
	writeAt(t, pathIn(bad, historyTemp+".stale"), []byte("abandoned"))
	if err := store.Unarchive("corrupt"); !errors.Is(err, ErrArchiveCorrupt) || !strings.Contains(err.Error(), pathIn(bad, historyGzip)) {
		t.Fatalf("unarchive damaged gzip: %v", err)
	}
	assertHistoryBytes(t, pathIn(bad, historyGzip), corrupt)
	assertAbsent(t, pathIn(store.root, "corrupt"))
	assertAbsent(t, pathIn(bad, historyFile))
	assertAbsent(t, pathIn(bad, historyTemp+".stale"))
	if corruptions != 2 {
		t.Fatalf("listing and refusing corrupted history reported %d corruptions", corruptions)
	}
}

// Block the first compression read after staging to exercise restore and rearchive deterministically.
type pausedCompression struct {
	context.Context
	stage         string
	pause, resume chan struct{}
}

func (c pausedCompression) Err() error {
	if _, err := os.Stat(c.stage); err == nil {
		select {
		case <-c.pause:
		default:
			close(c.pause)
		}
		select {
		case <-c.resume:
		case <-c.Done():
		}
	}
	return c.Context.Err()
}

func TestRestoreCanOvertakeCompressionWithoutPublishingStaleHistory(t *testing.T) {
	store := openFileStore(t)
	const id = "moving"
	root := pathIn(store.root, archiveDir)
	plain := []byte(strings.Repeat("{}\n", archiveMinBytes))
	writeAt(t, pathIn(pathIn(store.root, id), historyFile), plain)
	must(t, store.Archive(id, time.Now()))

	deadline, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	ctx := pausedCompression{deadline, archiveStage(root, id), make(chan struct{}), make(chan struct{})}
	resume := sync.OnceFunc(func() { close(ctx.resume) })
	defer resume()
	type result struct {
		count int
		err   error
	}
	worker := make(chan result, 1)
	go func() {
		n, err := store.CompressArchived(ctx, ArchiveCompressLimit)
		worker <- result{n, err}
	}()
	select {
	case <-ctx.pause:
	case <-deadline.Done():
		t.Fatal("compression never started", deadline.Err())
	}
	moved := make(chan error, 1)
	go func() {
		if err := store.Unarchive(id); err != nil {
			moved <- err
			return
		}
		log, err := store.OpenLog(id)
		if err == nil {
			_, err = log.AppendBatch([]json.RawMessage{json.RawMessage(`{"new":true}`)})
		}
		if err == nil {
			err = store.Archive(id, time.Now())
		}
		moved <- err
	}()
	select {
	case err := <-moved:
		must(t, err)
	case <-deadline.Done():
		t.Fatal("restore waited for compression", deadline.Err())
	}
	resume()
	got := <-worker
	if got.count != 0 || got.err != nil {
		t.Fatalf("compression accepted old bytes: %+v", got)
	}
	assertAbsent(t, pathIn(pathIn(root, id), historyGzip))
	assertHistoryBytes(t, pathIn(pathIn(root, id), historyFile), append(plain, []byte("{\"new\":true}\n")...))
	assertAbsent(t, ctx.stage)
}

func TestLiveGzipImportKeepsHistoryOnFirstWrite(t *testing.T) {
	for _, bind := range []bool{false, true} {
		name := "append"
		if bind {
			name = "binding"
		}
		t.Run(name, func(t *testing.T) {
			store := openFileStore(t)
			const id = "gzip-import"
			dir := pathIn(store.root, id)
			data := []byte(`{"role":"user","content":"cold import"}`)
			writeAt(t, pathIn(dir, historyGzip), packedBytes(t, data))
			if exists, err := store.Exists(id); !exists || err != nil {
				t.Fatalf("compressed history did not count as a session: %t, %v", exists, err)
			}
			rows, err := store.ReadSummaries(t.Context(), []string{id})
			must(t, err)
			if len(rows) != 1 || rows[0].FirstUserMessage == nil || *rows[0].FirstUserMessage != "cold import" {
				t.Fatalf("missing compressed live title: %+v", rows)
			}
			msgLog, err := store.OpenLog(id)
			must(t, err)
			log := msgLog.(*fileLog)
			if records := readRecords(t, log); len(records) != 1 || records[0] != string(data) {
				t.Fatalf("compressed live history: %v", records)
			}
			batch := []json.RawMessage{json.RawMessage(`{"new":true}`)}
			var result WriteResult
			if bind {
				result, err = log.CommitBinding(Metadata{Tags: []string{"imported"}}, batch)
			} else {
				result, err = log.AppendBatch(batch)
			}
			if result != Committed || err != nil {
				t.Fatalf("write to imported session: %v %v", result, err)
			}
			assertHistoryBytes(t, pathIn(dir, historyFile), append(data, []byte("\n{\"new\":true}\n")...))
			assertAbsent(t, pathIn(dir, historyGzip))
		})
	}
}
