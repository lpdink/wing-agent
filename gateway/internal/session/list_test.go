package session

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"testing"
	"time"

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
	if err := os.RemoveAll(filepath.Join(root, draftID)); err != nil {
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
	factsByOrder := []struct {
		id, stamp string
		key       float64
	}{
		{"a", "2025-01-01T00:00:00.000001100Z", 1735689600.000001},
		{"b", "2025-01-01T00:00:00.000001900Z", 1735689600.000001},
		{"20010101-000000-recovered", "unparseable", float64(time.Date(2001, 1, 1, 0, 0, 0, 0, time.Local).Unix())},
		{"unknown", "bad", 0},
		{"before-epoch", "1969-12-31T23:59:59Z", -1},
		{"year-one", "0001-01-01T00:00:00Z", -62135596800},
	}
	for _, facts := range factsByOrder {
		if err := store.SaveMetadata(facts.id, storage.Metadata{Tags: []string{"disk"}, LastInteraction: ptr(facts.stamp)}); err != nil {
			t.Fatal(err)
		}
	}
	rows, err := service.List(ctx, ListFilter{})
	if err != nil || len(rows) != len(factsByOrder) {
		t.Fatalf("full listing: %#v, %v", rows, err)
	}
	for index, facts := range factsByOrder {
		if row := rows[index]; row.ID != facts.id || row.SortTime != facts.key {
			t.Fatalf("row %d: got %s (%v), want %s (%v)", index, row.ID, row.SortTime, facts.id, facts.key)
		}
		row, err := service.ReadListRow(ctx, facts.id)
		if err != nil || row == nil || !reflect.DeepEqual(*row, rows[index]) {
			t.Fatalf("row %d: got %#v, want %#v, err %v", index, row, rows[index], err)
		}
	}
}

func TestListEpochUsesFirstLocalOccurrence(t *testing.T) {
	berlin, err := time.LoadLocation("Europe/Berlin")
	if err != nil {
		t.Fatal(err)
	}
	utc := time.Date(2025, 10, 26, 0, 15, 0, 0, time.UTC)
	for _, sample := range []struct{ id, stamp string }{
		{"unused", "2025-10-26T02:15:00.000000"},
		{"20251026-021500-generated", "invalid timestamp"},
		{"unused", "2025-10-26T02:15:00+02:00"},
	} {
		got, ok := sessionEpoch(sample.id, &sample.stamp, berlin)
		if !ok || !got.Equal(utc) {
			t.Fatalf("epoch for %+v: %s (%t), want %s", sample, got, ok, utc)
		}
	}
	offset, ok := sessionEpoch("unused", ptr("2025-10-26T00:30:00Z"), berlin)
	if !ok || !utc.Before(offset) {
		t.Fatalf("explicit offset: %s (%t)", offset, ok)
	}
}

func TestListPreservesHealthyRowsAlongsideBadHistory(t *testing.T) {
	ctx := testContext(t)
	root := filepath.Join(t.TempDir(), "sessions")
	service, store := newListService(t, root)
	for _, id := range []string{"a-healthy", "z-loop"} {
		if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Symlink("history.jsonl", filepath.Join(root, "z-loop", "history.jsonl")); err != nil {
		t.Fatal(err)
	}
	if err := store.SaveMetadata("a-healthy", storage.Metadata{Tags: []string{"kept"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Create(ctx, CreateOptions{ID: ptr("memory"), Backend: ptr("memory")}); err != nil {
		t.Fatal(err)
	}
	if err := service.memory.SaveMetadata("memory", storage.Metadata{Tags: []string{"kept"}}); err != nil {
		t.Fatal(err)
	}
	for _, filter := range []ListFilter{{}, {Statuses: []string{"idle"}}} {
		rows, err := service.List(ctx, filter)
		if err != nil || len(rows) != 2 || rows[0].ID != "a-healthy" || rows[1].ID != "memory" {
			t.Fatalf("filter %+v: %#v, %v", filter, rows, err)
		}
		for _, want := range rows {
			got, err := service.ReadListRow(ctx, want.ID)
			if err != nil || got == nil || !reflect.DeepEqual(*got, want) {
				t.Fatalf("delta for %s: %#v, %v", want.ID, got, err)
			}
		}
	}
	if row, err := service.ReadListRow(ctx, "z-loop"); err != nil || row != nil {
		t.Fatalf("bad delta: %#v, %v", row, err)
	}
}

type trackedSummaryStore struct {
	*storage.FileStore
	reads int
}

func (s *trackedSummaryStore) ReadSummaries(ctx context.Context, ids []string) ([]storage.Summary, error) {
	s.reads++
	return s.FileStore.ReadSummaries(ctx, ids)
}

func TestListCancelledColdRequests(t *testing.T) {
	ctx, cancel := context.WithCancel(testContext(t))
	defer cancel()
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	if err := store.SaveMetadata("cold", storage.Metadata{Tags: []string{"cold"}}); err != nil {
		t.Fatal(err)
	}
	tracked := &trackedSummaryStore{FileStore: store}
	cfg := serviceConfig(t)
	service := NewService(ctx, Options{File: tracked, Config: func() *settings.Config { return cfg }})
	t.Cleanup(func() { _ = service.Close(context.Background()) })
	cancel()
	if rows, err := service.List(ctx, ListFilter{}); !errors.Is(err, context.Canceled) || rows != nil {
		t.Fatalf("full list: %#v, %v", rows, err)
	}
	if row, err := service.ReadListRow(ctx, "cold"); !errors.Is(err, context.Canceled) || row != nil {
		t.Fatalf("delta: %#v, %v", row, err)
	}
	if tracked.reads != 0 {
		t.Fatalf("canceled reads called storage %d times", tracked.reads)
	}
}

func TestListReportsPermissionFailureOfAnExistingSummary(t *testing.T) {
	ctx := testContext(t)
	root := filepath.Join(t.TempDir(), "sessions")
	service, _ := newListService(t, root)
	const id = "permission-test"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id), Title: ptr("visible")}); err != nil {
		t.Fatal(err)
	}
	metadata := filepath.Join(root, id, "metadata.json")
	if err := os.Chmod(metadata, 0); err != nil {
		t.Fatal(err)
	}
	if _, err := os.ReadFile(metadata); err == nil {
		t.Skip("process can read metadata with no permissions")
	}
	if _, err := service.List(ctx, ListFilter{}); !errors.Is(err, ErrListUnavailable) || !errors.Is(err, os.ErrPermission) {
		t.Fatalf("list fault: %v", err)
	}
	if _, err := service.ReadListRow(ctx, id); !errors.Is(err, ErrListUnavailable) || !errors.Is(err, os.ErrPermission) {
		t.Fatalf("row fault: %v", err)
	}
	if err := os.Chmod(metadata, 0o600); err != nil {
		t.Fatal(err)
	}
	if rows, err := service.List(ctx, ListFilter{}); err != nil || len(rows) != 1 || rows[0].ID != id {
		t.Fatalf("list after restored permissions: %+v, %v", rows, err)
	}
}
