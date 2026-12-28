package storage

import (
	"errors"
	"os"
	"syscall"
	"testing"
	"time"
)

func TestMetadataFailurePreservesOriginal(t *testing.T) {
	for _, tc := range []struct{ kind, data string }{
		{"invalid", `{"yolo":false,"tools":[],"usage":{"turns":null}}`},
		{"null-tools", `{"tools":null,"usage":{"turns":7}}`},
		{"null-usage", `{"tools":[],"usage":null}`},
		{"empty", ""}, {"directory", ""}, {"dangling", ""}, {"permission", `{"yolo":false,"tools":[]}`},
	} {
		t.Run(tc.kind, func(t *testing.T) {
			store := openFileStore(t)
			const id = "cold"
			dir := pathIn(store.root, id)
			path := pathIn(dir, metadataFile)
			history := pathIn(dir, historyFile)
			writeAt(t, history, []byte(oldRecord+"\n"))
			var cause error
			original := []byte(tc.data)
			switch tc.kind {
			case "directory":
				must(t, os.Mkdir(path, 0700))
				cause = os.ErrInvalid
			case "dangling":
				must(t, os.Symlink("absent", path))
				cause = syscall.ELOOP
			case "permission":
				if os.Geteuid() == 0 {
					t.Skip("requires unreadable file permissions")
				}
				writeAt(t, path, original)
				must(t, os.Chmod(path, 0))
				cause = os.ErrPermission
			default:
				writeAt(t, path, original)
			}
			if meta, err := store.LoadMetadata(id); meta != nil || !errors.Is(err, ErrMetadataUnavailable) || cause != nil && !errors.Is(err, cause) {
				t.Errorf("load: %+v %v", meta, err)
			}
			if listed, err := store.IsListedSession(id); err == nil || listed {
				t.Errorf("archive eligibility: %t %v", listed, err)
			}
			if err := store.SaveMetadata(id, bindingMetadata("Read")); err == nil {
				t.Fatal("replaced broken metadata")
			}
			log, err := store.OpenLog(id)
			must(t, err)
			if result, err := commitTestBinding(log, bindingMetadata("Read"), newRecord); err == nil || result != NotCommitted {
				t.Fatalf("binding write: %v %v", result, err)
			}
			if err := store.Archive(id, time.Now()); err == nil {
				t.Fatal("moved damaged session")
			}
			assertHistoryBytes(t, history, []byte(oldRecord+"\n"))
			switch tc.kind {
			case "directory":
				if info, err := os.Stat(path); err != nil || !info.IsDir() {
					t.Fatal(err)
				}
			case "dangling":
				if target, err := os.Readlink(path); err != nil || target != "absent" {
					t.Fatal(target, err)
				}
			default:
				must(t, os.Chmod(path, 0600))
				assertHistoryBytes(t, path, original)
			}
		})
	}
}

func TestMetadataFailureBlocksRestore(t *testing.T) {
	store := openFileStore(t)
	const id = "frozen"
	path := pathIn(pathIn(pathIn(store.root, archiveDir), id), metadataFile)
	broken := []byte(`{"session_name":"keep","usage":{"turns":2.01}}`)
	writeAt(t, path, broken)
	for _, load := range []func(string) (*Metadata, error){store.LoadArchivedMetadata, store.LoadCanonicalArchivedMetadata} {
		if m, err := load(id); m != nil || err == nil {
			t.Errorf("read corrupt archive: %+v %v", m, err)
		}
	}
	if entries, err := store.ListArchived(); err == nil || len(entries) != 0 {
		t.Errorf("rebuilt incomplete index: %+v %v", entries, err)
	}
	if err := store.Unarchive(id); err == nil {
		t.Fatal("restored damaged session")
	}
	assertAbsent(t, pathIn(store.root, id))
	assertHistoryBytes(t, path, broken)
	writeAt(t, path, []byte(`{"session_name":"keep","yolo":false,"tools":[]}`))
	must(t, store.Unarchive(id))
	if meta, err := store.LoadMetadata(id); err != nil || meta == nil || meta.Yolo == nil || *meta.Yolo || meta.Tools == nil || len(*meta.Tools) != 0 {
		t.Fatalf("repair: %+v %v", meta, err)
	}
}

func TestMetadataFailureCannotSeedCatalogOrDisableOverrides(t *testing.T) {
	store := openFileStore(t)
	dir := pathIn(store.root, "damaged")
	path := pathIn(dir, metadataFile)
	writeAt(t, pathIn(dir, historyFile), []byte(oldRecord+"\n"))
	for _, raw := range []string{`{"yolo":NaN}`, `{"tools":Infinity}`, `{"usage":-Infinity}`, `{"usage":{"prompt_tokens":NaN}}`} {
		writeAt(t, path, []byte(raw))
		if m, err := store.LoadMetadata("damaged"); m != nil || !errors.Is(err, ErrMetadataUnavailable) {
			t.Fatalf("accepted %s: %+v %v", raw, m, err)
		}
		if rows, err := store.CatalogSummaries(t.Context()); err != nil || len(rows) != 0 {
			t.Fatalf("attributed invalid snapshot: %v %v", rows, err)
		}
		rows, err := store.ReadSummaries(t.Context(), nil)
		must(t, err)
		if len(rows) != 1 || rows[0].FirstUserMessage == nil || *rows[0].FirstUserMessage != "confirmed" {
			t.Fatalf("lost history: %+v", rows)
		}
		assertHistoryBytes(t, path, []byte(raw))
	}
	writeAt(t, path, []byte(`{"session_name":"fixed","yolo":false,"extra":NaN}`))
	rows, err := store.CatalogSummaries(t.Context())
	must(t, err)
	if len(rows) != 1 || rows[0].Metadata.Yolo == nil || *rows[0].Metadata.Yolo {
		t.Fatalf("repaired row %+v", rows)
	}
}
