package memory

import (
	"encoding/json"
	"log/slog"
	"os"
	"path/filepath"
	"slices"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestTraceRootFollowsSymlinkBeforeParent(t *testing.T) {
	base := t.TempDir()
	base, err := filepath.EvalSymlinks(base)
	if err != nil {
		t.Fatal(err)
	}
	t.Chdir(base)
	leaf := filepath.Join(base, "actual", "leaf")
	actual := filepath.Join(base, "actual", "sessions")
	decoy := filepath.Join(base, "sessions")
	for _, dir := range []string{leaf, actual, decoy} {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Symlink(leaf, filepath.Join(base, "link")); err != nil {
		t.Fatal(err)
	}
	const alias = "link/../sessions"
	const session = "same-session"
	ctx := t.Context()
	store := newTestStore(t)
	appendInput := func(files *storage.FileStore, row string) {
		t.Helper()
		log, err := files.OpenLog(session)
		if err != nil {
			t.Fatal(err)
		}
		defer log.Seal()
		if _, err := log.AppendBatch([]json.RawMessage{json.RawMessage(row)}); err != nil {
			t.Fatal(err)
		}
	}
	collect := func(root string, files *storage.FileStore) {
		t.Helper()
		index, err := NewIndexer(store, root, files.OpenHistoryForTrace, slog.Default(), nil)
		if err != nil {
			t.Fatal(err)
		}
		defer index.Close()
		if err := index.Step(ctx); err != nil {
			t.Fatal(err)
		}
	}
	search := func(text string) []Hit {
		t.Helper()
		page, err := store.Browse(ctx, Browse{Text: &text})
		return must(t, page, err).Items
	}
	files, err := storage.NewFile(alias)
	files = must(t, files, err)
	appendInput(files, `{"role":"user","uuid":"original","content":"--aliased-history"}`)
	collect(alias, files)
	original := search("--aliased-history")
	if len(original) != 1 {
		t.Fatalf("index must discover aliased history: %+v", original)
	}
	cursor, err := store.traceCursor(ctx, actual, session)
	if err != nil || cursor.offset == 0 {
		t.Fatalf("missing physical-root cursor: %+v, %v", cursor, err)
	}

	// The same session ID under the other root must survive a reset via the alias.
	other, err := storage.NewFile(decoy)
	other = must(t, other, err)
	appendInput(other, `{"role":"user","uuid":"unrelated","content":"--other-history"}`)
	collect(decoy, other)
	collect(actual, files)
	if got := search("--aliased-history"); len(got) != 1 || got[0].ID != original[0].ID {
		t.Fatalf("canonical restart must reuse the trace: %+v", got)
	}
	unrelated := search("--other-history")
	if len(unrelated) != 1 {
		t.Fatalf("missing other root trace: %+v", unrelated)
	}
	if err := store.ResetTrace(ctx, base+"/"+alias, session); err != nil {
		t.Fatal(err)
	}
	if got := search("--aliased-history"); len(got) != 0 {
		t.Fatalf("reset must clear the alias's trace: %+v", got)
	}
	if got := search("--other-history"); len(got) != 1 || got[0].ID != unrelated[0].ID {
		t.Fatalf("reset touched the other root: %+v", got)
	}
	ids, err := store.traceCursorIDs(ctx, actual, "", 10)
	if err != nil || len(ids) != 0 {
		t.Fatalf("reset left cursor IDs %v, %v", ids, err)
	}
	ids, err = store.traceCursorIDs(ctx, decoy, "", 10)
	if err != nil || !slices.Equal(ids, []string{session}) {
		t.Fatalf("other root cursor IDs %v, %v", ids, err)
	}
}
