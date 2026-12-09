package session

import (
	"context"
	"os"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func newListService(t *testing.T, root string) (*Service, *storage.FileStore) {
	t.Helper()
	store, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	cfg := serviceConfig(t)
	service := NewService(testContext(t), Options{File: store, Config: func() *settings.Config { return cfg }})
	t.Cleanup(func() { _ = service.Close(context.Background()) })
	return service, store
}

func TestListKeepsMemoryRowsWhenFileRootIsUnavailable(t *testing.T) {
	for _, condition := range []string{"missing", "file", "symlink loop", "permission denied"} {
		t.Run(condition, func(t *testing.T) {
			ctx := testContext(t)
			root := filepath.Join(t.TempDir(), "sessions")
			service, store := newListService(t, root)
			if _, err := service.Create(ctx, CreateOptions{ID: ptr("memory"), Backend: ptr("memory")}); err != nil {
				t.Fatal(err)
			}
			if err := service.memory.SaveMetadata("memory", storage.Metadata{Tags: []string{"memory"}}); err != nil {
				t.Fatal(err)
			}
			if _, err := service.Create(ctx, CreateOptions{ID: ptr("file")}); err != nil {
				t.Fatal(err)
			}
			if err := store.SaveMetadata("file", storage.Metadata{Tags: []string{"disk"}}); err != nil {
				t.Fatal(err)
			}
			rows, err := service.List(ctx, ListFilter{})
			if err != nil || len(rows) != 2 {
				t.Fatalf("healthy listing: %#v, %v", rows, err)
			}
			if condition == "permission denied" {
				if err := os.Chmod(root, 0); err != nil {
					t.Fatal(err)
				}
				t.Cleanup(func() { _ = os.Chmod(root, 0o700) })
				if _, err := os.ReadDir(root); err == nil {
					t.Skip("process can read a directory with no permissions")
				}
			} else {
				if err := os.Rename(root, root+"-moved"); err != nil {
					t.Fatal(err)
				}
				switch condition {
				case "file":
					if err := os.WriteFile(root, nil, 0o600); err != nil {
						t.Fatal(err)
					}
				case "symlink loop":
					if err := os.Symlink(filepath.Base(root), root); err != nil {
						t.Fatal(err)
					}
				}
			}

			for _, filter := range []ListFilter{{}, {Statuses: []string{"idle"}}} {
				rows, err := service.List(ctx, filter)
				if err != nil || len(rows) != 1 || rows[0].ID != "memory" || rows[0].Status != "idle" {
					t.Fatalf("filter %+v: %#v, %v", filter, rows, err)
				}
				row, err := service.ReadListRow(ctx, "memory")
				if err != nil || row == nil || !reflect.DeepEqual(*row, rows[0]) {
					t.Fatalf("memory delta: %#v, %v", row, err)
				}
			}
			for _, id := range []string{"file", "unknown"} {
				if row, err := service.ReadListRow(ctx, id); err != nil || row != nil {
					t.Fatalf("missing delta %q: %#v, %v", id, row, err)
				}
			}
			rows, err = service.List(ctx, ListFilter{Statuses: []string{"waiting"}})
			if err != nil || rows == nil || len(rows) != 0 {
				t.Fatalf("waiting listing: %#v, %v", rows, err)
			}
		})
	}
}

func TestListDeltaUsesExactDirectoryKey(t *testing.T) {
	ctx := testContext(t)
	root := filepath.Join(t.TempDir(), "sessions")
	service, store := newListService(t, root)
	const draftID, alias = "case-draft", "CASE-DRAFT"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(draftID)}); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(filepath.Join(root, draftID)); err != nil {
		t.Fatal(err)
	}
	if err := store.SaveMetadata(alias, storage.Metadata{Tags: []string{"disk"}}); err != nil {
		t.Fatal(err)
	}
	rows, err := service.List(ctx, ListFilter{})
	if err != nil || len(rows) != 1 || rows[0].ID != alias || rows[0].Status != "inactive" {
		t.Fatalf("full listing: %#v, %v", rows, err)
	}
	row, err := service.ReadListRow(ctx, alias)
	if err != nil || row == nil || !reflect.DeepEqual(*row, rows[0]) {
		t.Fatalf("stored key delta: %#v, %v", row, err)
	}
	if row, err := service.ReadListRow(ctx, draftID); err != nil || row != nil {
		t.Fatalf("draft key delta: %#v, %v", row, err)
	}
	if rows, err := service.List(ctx, ListFilter{Statuses: []string{"idle"}}); err != nil || rows == nil || len(rows) != 0 {
		t.Fatalf("active listing: %#v, %v", rows, err)
	}
}

func TestListSortTimeMatchesSingleRows(t *testing.T) {
	ctx := testContext(t)
	service, store := newListService(t, filepath.Join(t.TempDir(), "sessions"))
	for _, facts := range []struct{ id, stamp string }{
		{"a", "2025-01-01T00:00:00.000001100Z"},
		{"b", "2025-01-01T00:00:00.000001900Z"},
		{"unknown", "bad"},
		{"before-epoch", "1969-12-31T23:59:59Z"},
	} {
		if err := store.SaveMetadata(facts.id, storage.Metadata{Tags: []string{"disk"}, LastInteraction: ptr(facts.stamp)}); err != nil {
			t.Fatal(err)
		}
	}
	rows, err := service.List(ctx, ListFilter{})
	want := []string{"a", "b", "unknown", "before-epoch"}
	if err != nil || len(rows) != len(want) {
		t.Fatalf("full listing: %#v, %v", rows, err)
	}
	for index, id := range want {
		row, err := service.ReadListRow(ctx, id)
		if err != nil || row == nil || !reflect.DeepEqual(*row, rows[index]) {
			t.Fatalf("row %d: got %#v, want %#v, err %v", index, row, rows[index], err)
		}
	}
}
