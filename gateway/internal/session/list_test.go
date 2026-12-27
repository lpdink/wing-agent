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
				delta, err := service.ReadListRows(ctx, []string{"file", "memory", "unknown"})
				if err != nil || !reflect.DeepEqual(delta, []*Row{nil, &rows[0], nil}) {
					t.Fatalf("unavailable root delta: %#v, %v", delta, err)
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
	delta, err := service.ReadListRows(ctx, []string{alias, draftID})
	if err != nil || !reflect.DeepEqual(delta, []*Row{&rows[0], nil}) {
		t.Fatalf("exact key delta: %#v, %v", delta, err)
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
		row, err := service.ReadListRows(ctx, []string{facts.id})
		if err != nil || !reflect.DeepEqual(row, []*Row{&rows[index]}) {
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
		delta, err := service.ReadListRows(ctx, []string{"memory", "z-loop", "a-healthy"})
		if err != nil || !reflect.DeepEqual(delta, []*Row{&rows[1], nil, &rows[0]}) {
			t.Fatalf("bad history delta: %#v, %v", delta, err)
		}
	}
}

type trackedSummaryStore struct {
	Backend
	reads [][]string
}

func (s *trackedSummaryStore) ReadSummaries(ctx context.Context, ids []string) ([]storage.Summary, error) {
	s.reads = append(s.reads, ids)
	return s.Backend.ReadSummaries(ctx, ids)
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
	tracked := &trackedSummaryStore{Backend: store}
	cfg := serviceConfig(t)
	service := NewService(ctx, Options{File: tracked, Config: func() *settings.Config { return cfg }})
	t.Cleanup(func() { _ = service.Close(context.Background()) })
	cancel()
	if rows, err := service.List(ctx, ListFilter{}); !errors.Is(err, context.Canceled) || rows != nil {
		t.Fatalf("full list: %#v, %v", rows, err)
	}
	if row, err := service.ReadListRows(ctx, []string{"cold"}); !errors.Is(err, context.Canceled) || row != nil {
		t.Fatalf("delta: %#v, %v", row, err)
	}
	if len(tracked.reads) != 0 {
		t.Fatalf("canceled reads called storage %d times", len(tracked.reads))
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
	if _, err := service.ReadListRows(ctx, []string{id}); !errors.Is(err, ErrListUnavailable) || !errors.Is(err, os.ErrPermission) {
		t.Fatalf("row fault: %v", err)
	}
	if err := os.Chmod(metadata, 0o600); err != nil {
		t.Fatal(err)
	}
	if rows, err := service.List(ctx, ListFilter{}); err != nil || len(rows) != 1 || rows[0].ID != id {
		t.Fatalf("list after restored permissions: %+v, %v", rows, err)
	}
}

func TestListBatchSelectsEachBackendOnce(t *testing.T) {
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	file := &trackedSummaryStore{Backend: store}
	memory := &trackedSummaryStore{Backend: storage.NewMemory()}
	if err := file.SaveMetadata("hidden", storage.Metadata{Tags: []string{"bad tag"}}); err != nil {
		t.Fatal(err)
	}
	ids := []string{"z", "memory", "hidden", "file", "a", "bad/id"}
	owners := []*Session{nil, {managed: &managedSession{store: memory}}, nil, {managed: &managedSession{store: file}}, nil, nil}
	got, err := readListBatch(t.Context(), ids, owners, file, memory)
	if err != nil || len(got) != 1 || got["hidden"] == nil {
		t.Fatalf("batch: %+v, %v", got, err)
	}
	if !reflect.DeepEqual(file.reads, [][]string{{"z", "hidden", "file", "a"}}) ||
		!reflect.DeepEqual(memory.reads, [][]string{{"z", "memory", "a"}}) {
		t.Fatalf("file selections %v, memory selections %v", file.reads, memory.reads)
	}
}

func TestListDeltaMixedOwnersAndHiddenRows(t *testing.T) {
	ctx := testContext(t)
	file, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	s := coverageService(t, ctx, Options{File: archiveSummaryStore{file, file.ReadSummaries}})
	for _, backend := range []string{"memory", "file"} {
		if _, err := s.Create(ctx, CreateOptions{ID: &backend, Backend: &backend}); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := s.Create(ctx, CreateOptions{ID: ptr("disk-owner"), Title: ptr("titled")}); err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"memory", "file", "both", "fallback", "hidden", "disk-owner"} {
		if err := s.memory.SaveMetadata(id, storage.Metadata{SessionName: ptr("ram")}); err != nil {
			t.Fatal(err)
		}
	}
	for _, id := range []string{"memory", "both"} {
		if err := file.SaveMetadata(id, storage.Metadata{SessionName: ptr("disk")}); err != nil {
			t.Fatal(err)
		}
	}
	if err := file.SaveMetadata("hidden", storage.Metadata{Tags: []string{"bad tag"}}); err != nil {
		t.Fatal(err)
	}
	ids := []string{"fallback", "hidden", "both", "memory", "file", "gone", "bad/id", "both", "disk-owner"}
	rows, err := s.ReadListRows(ctx, ids)
	if err != nil || len(rows) != len(ids) {
		t.Fatalf("delta: %+v, %v", rows, err)
	}
	visible := make(map[string]*Row)
	for i, name := range []string{"ram", "", "disk", "ram", "", "", "", "disk", "titled"} {
		row := rows[i]
		if name == "" {
			if row != nil {
				t.Errorf("%s unexpectedly visible: %+v", ids[i], row)
			}
			continue
		}
		status := "inactive"
		if ids[i] == "memory" || ids[i] == "disk-owner" {
			status = "idle"
		}
		if row == nil || row.ID != ids[i] || value(row.Name) != name || row.Status != status {
			t.Fatalf("slot %d: %+v, want %s from %s (%s)", i, row, ids[i], name, status)
		}
		visible[row.ID] = row
	}
	for _, tc := range []struct {
		name   string
		filter ListFilter
		want   []string
	}{
		{"all", ListFilter{}, []string{"disk-owner", "memory", "both", "fallback"}},
		{"idle", ListFilter{Statuses: []string{"idle"}}, []string{"disk-owner", "memory"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := s.List(ctx, tc.filter)
			if err != nil || len(got) != len(tc.want) {
				t.Fatalf("snapshot: %+v, %v", got, err)
			}
			for i, id := range tc.want {
				if !reflect.DeepEqual(&got[i], visible[id]) {
					t.Errorf("snapshot row %d: %+v, want delta for %s: %+v", i, got[i], id, visible[id])
				}
			}
		})
	}
}

func TestListDeltaNeedsConfigOnlyForSummaries(t *testing.T) {
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	file := &trackedSummaryStore{Backend: store}
	s := NewService(t.Context(), Options{File: file})
	defer s.Close(t.Context())
	if rows, err := s.ReadListRows(t.Context(), nil); err != nil || len(rows) != 0 || len(file.reads) != 0 {
		t.Fatalf("empty batch: %v, %v, reads %v", rows, err, file.reads)
	}
	if rows, err := s.ReadListRows(t.Context(), []string{"gone"}); err != nil || len(rows) != 1 || rows[0] != nil {
		t.Fatalf("deleted batch: %v, %v", rows, err)
	}
	if err := store.SaveMetadata("found", storage.Metadata{SessionName: ptr("disk")}); err != nil {
		t.Fatal(err)
	}
	if rows, err := s.ReadListRows(t.Context(), []string{"gone", "found"}); err == nil || rows != nil {
		t.Fatalf("unconfigured batch: %v, %v", rows, err)
	}
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	cfg := serviceConfig(t)
	s.options.Config = func() *settings.Config { cancel(); return cfg }
	if rows, err := s.ReadListRows(ctx, []string{"found"}); !errors.Is(err, context.Canceled) || rows != nil {
		t.Fatalf("canceled projection: %v, %v", rows, err)
	}
}

func TestListDeltaRejectsFailedOrInvalidBatch(t *testing.T) {
	fault := errors.New("read failure")
	for _, tc := range []struct {
		name string
		rows []storage.Summary
		err  error
		want error
	}{
		{"failure", []storage.Summary{{ID: "a"}}, fault, fault},
		{"unknown", []storage.Summary{{ID: "c"}}, nil, ErrListUnavailable},
		{"duplicate", []storage.Summary{{ID: "a"}, {ID: "a"}}, nil, ErrListUnavailable},
		{"canceled", nil, fault, context.Canceled},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			store := &archiveSummaryStore{read: func(readCtx context.Context, ids []string) ([]storage.Summary, error) {
				if readCtx != ctx || !reflect.DeepEqual(ids, []string{"a", "b"}) {
					t.Fatalf("wrong context or selection: %v", ids)
				}
				if tc.want == context.Canceled {
					cancel()
				}
				return tc.rows, tc.err
			}}
			s := coverageService(t, t.Context(), Options{File: store})
			rows, err := s.ReadListRows(ctx, []string{"a", "b"})
			if rows != nil || !errors.Is(err, tc.want) || tc.want != context.Canceled && !errors.Is(err, ErrListUnavailable) {
				t.Fatalf("failed batch: %v, %v", rows, err)
			}
		})
	}
}
