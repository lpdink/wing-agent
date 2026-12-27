package memory

import (
	"context"
	"database/sql"
	"errors"
	"os"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"
)

func memorySQL(t *testing.T, db *sql.DB, query string, args ...any) {
	t.Helper()
	if _, err := db.ExecContext(t.Context(), query, args...); err != nil {
		t.Fatal(err)
	}
}

func memoryPage(t *testing.T, s *Store, query Browse) Page {
	t.Helper()
	p, err := s.Browse(t.Context(), query)
	return must(t, p, err)
}

func TestRebuildRestoresSearchStagesAndOriginalInstants(t *testing.T) {
	ctx, s := t.Context(), newTestStore(t)
	origin := Origin{SessionID: "source", ModelName: "model", Workspace: new("/project")}
	var saved []Receipt
	for i, body := range []string{"gzip history.jsonl.gz", "gzip history jsonl gz", "gzip", "gzip history.jsonl.gz"} {
		instant := "2026-06-01T06:20:00.000001-04:00"
		if i == 3 {
			instant = "2026-06-01T10:20:00.000002Z"
		}
		r, err := s.CreateDream(ctx, "snapshot", body, origin, "boundary", instant)
		saved = append(saved, must(t, r, err))
	}
	q := Browse{
		Text: new("gzip history.jsonl.gz"), Sources: []string{Dream},
		SessionID: &origin.SessionID, Workspace: origin.Workspace, ModelName: &origin.ModelName, MessageUUID: new("boundary"),
		Since: new("2026-06-01T12:20:00.000001+02"), Until: new("2026-06-01T12:20:00.000002+0200"), Limit: new(int64(1)),
	}
	check := func(store *Store) {
		t.Helper()
		for i, want := range saved[:3] {
			q.Offset = new(int64(i))
			p := memoryPage(t, store, q)
			var next *int64
			if i < 2 {
				next = new(int64(i + 1))
			}
			if len(p.Items) != 1 || !reflect.DeepEqual(p.Items[0].Receipt, want) || !reflect.DeepEqual(p.NextOffset, next) {
				t.Fatalf("stage %d: %+v, want %+v", i, p, want)
			}
		}
	}
	check(s)
	db := s.pools.Load().writer
	memorySQL(t, db, `PRAGMA user_version=0; INSERT INTO memory_fts(memory_fts) VALUES ('delete-all')`)
	if _, err := s.Browse(ctx, q); !errors.Is(err, errUnavailable) {
		t.Fatalf("stale search: %v", err)
	}
	if err := s.Delete(ctx, saved[0].ID); !errors.Is(err, errUnavailable) {
		t.Fatalf("stale delete: %v", err)
	}
	fresh := New(s.path, nil)
	defer fresh.Close()
	check(fresh)
	q.Offset = nil
	q.Since, q.Until = q.Until, q.Since
	if _, err := fresh.Browse(ctx, q); err == nil || !strings.Contains(err.Error(), "earlier") {
		t.Fatalf("reversed interval: %v", err)
	}
}

func TestFailedEditRollsBackPostingsAndAllowsRetry(t *testing.T) {
	ctx, s := t.Context(), newTestStore(t)
	original, err := s.Create(ctx, "policy", "--retained", &Origin{SessionID: "writer", ModelName: "m"})
	must(t, original, err)
	db := s.pools.Load().writer
	memorySQL(t, db, `CREATE TRIGGER block_edit AFTER UPDATE ON memory_documents BEGIN SELECT RAISE(ABORT, 'private marker'); END`)
	patch := Patch{Content: new("--revised")}
	if _, err := s.Update(ctx, original.ID, patch); !errors.Is(err, errUnavailable) {
		t.Fatalf("failed edit: %v", err)
	}
	check := func(kept, absent string, receipt Receipt) {
		t.Helper()
		d, err := s.Get(ctx, original.ID)
		if err != nil || !reflect.DeepEqual(d.Receipt, receipt) || d.Content != kept {
			t.Fatalf("detail: %+v %v", d, err)
		}
		hits := memoryPage(t, s, Browse{Text: &kept}).Items
		if len(hits) != 1 || hits[0].ID != original.ID || len(memoryPage(t, s, Browse{Text: &absent}).Items) != 0 {
			t.Fatalf("wrong postings for %s: %+v", kept, hits)
		}
	}
	check("--retained", "--revised", original)
	// busy_timeout is connection-local. Delete must use the writer configured here.
	db.SetMaxOpenConns(1)
	memorySQL(t, db, `DROP TRIGGER block_edit; PRAGMA busy_timeout=0`)
	locker, err := sql.Open("sqlite", s.path)
	must(t, locker, err)
	defer locker.Close()
	locker.SetMaxOpenConns(1)
	memorySQL(t, locker, "BEGIN IMMEDIATE")
	var problem *Error
	err = s.Delete(ctx, original.ID)
	if !errors.As(err, &problem) || problem.Code != "memory_busy" || !strings.Contains(problem.Detail, "did not commit") {
		t.Fatalf("blocked delete: %v", err)
	}
	check("--retained", "--revised", original)
	memorySQL(t, locker, "ROLLBACK")
	updated, err := s.Update(ctx, original.ID, patch)
	if err != nil || updated.UpdatedAt == nil || !sameOptional(updated.TS, original.TS) {
		t.Fatalf("retry: %+v %v", updated, err)
	}
	check("--revised", "--retained", updated)
}

func TestIncompatibleLibraryCanBeRepairedWithoutLosingNotes(t *testing.T) {
	ctx, s := t.Context(), newTestStore(t)
	r, err := s.Create(ctx, "policy", "--original", nil)
	must(t, r, err)
	db := s.pools.Load().writer
	memorySQL(t, db, `CREATE TRIGGER clear_notes AFTER DELETE ON trace_cursors BEGIN DELETE FROM memory_documents; END`)
	cold := New(s.path, nil)
	defer cold.Close()
	if _, err := cold.Get(ctx, r.ID); !errors.Is(err, errSchema) {
		t.Fatalf("trigger not rejected: %v", err)
	}
	memorySQL(t, db, `DROP TRIGGER clear_notes; UPDATE memory_metadata SET trace_projection=trace_projection+1`)
	if _, err := cold.Get(ctx, r.ID); !errors.Is(err, errUnavailable) {
		t.Fatalf("future projection: %v", err)
	}
	memorySQL(t, db, `UPDATE memory_metadata SET trace_projection=trace_projection-1`)
	if err := s.Close(); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(s.path, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(s.path+"-journal", 0o700); err != nil {
		t.Fatal(err)
	}
	if _, err := cold.Get(ctx, r.ID); !errors.Is(err, errUnavailable) {
		t.Fatalf("nonregular sidecar: %v", err)
	}
	if err := os.Remove(s.path + "-journal"); err != nil {
		t.Fatal(err)
	}
	hits := memoryPage(t, cold, Browse{Text: new("--original")}).Items
	if len(hits) != 1 || hits[0].ID != r.ID {
		t.Fatalf("lost original: %+v", hits)
	}
	if info, err := os.Stat(s.path); err != nil || info.Mode().Perm() != 0o600 {
		t.Fatalf("file permissions: %v %v", info, err)
	}
}

func TestCorruptReceiptDoesNotLeakPartialResultsOrReads(t *testing.T) {
	ctx, s := t.Context(), newTestStore(t)
	bad, err := s.Create(ctx, "policy", "damaged", nil)
	must(t, bad, err)
	good, err := s.Create(ctx, "policy", "preserved", nil)
	must(t, good, err)
	var observed []string
	s.observe = func(metric, source string) { observed = append(observed, metric+"/"+source) }
	db := s.pools.Load().writer
	memorySQL(t, db, `UPDATE memory_documents SET session_id='missing-model' WHERE id=?`, bad.ID)
	if p, err := s.Browse(ctx, Browse{}); !errors.Is(err, errUnavailable) || len(p.Items) != 0 {
		t.Fatalf("mixed page: %+v %v", p, err)
	}
	if _, err := s.Get(ctx, bad.ID); !errors.Is(err, errUnavailable) {
		t.Fatalf("detail: %v", err)
	}
	if _, err := s.Update(ctx, bad.ID, Patch{Content: new("rewrite")}); !errors.Is(err, errUnavailable) {
		t.Fatalf("edit: %v", err)
	}
	if d, err := s.Get(ctx, good.ID); err != nil || d.Content != "preserved" {
		t.Fatalf("other note: %+v %v", d, err)
	}
	memorySQL(t, db, `UPDATE memory_documents SET session_id=NULL WHERE id=?`, bad.ID)
	hits := memoryPage(t, s, Browse{Text: new("damaged")}).Items
	if len(hits) != 1 || hits[0].ID != bad.ID || !slices.Equal(observed, []string{"reads/explicit", "hits/explicit"}) {
		t.Fatalf("repaired page: %+v, observations: %v", hits, observed)
	}
}

func TestExpiredWriteWarnsBeforeRetryAndCancellationPropagates(t *testing.T) {
	ctx, s := t.Context(), newTestStore(t)
	memoryPage(t, s, Browse{})
	expired, stop := context.WithDeadline(ctx, time.Now().Add(-time.Second))
	defer stop()
	var problem *Error
	_, err := s.Create(expired, "expired", "body", nil)
	if !errors.As(err, &problem) || problem.Status != 504 || !strings.Contains(problem.Detail, "search before retrying") {
		t.Fatalf("expired write: %v", err)
	}
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if _, err := s.Create(cancelled, "cancelled", "body", nil); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancel: %v", err)
	}
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 0 {
		t.Fatalf("unexpected writes: %+v", p)
	}
}

func TestMissingIndexRejectsMutationsWithoutLosingOriginal(t *testing.T) {
	ctx, s := t.Context(), newTestStore(t)
	original, err := s.Create(ctx, "policy", "--old", nil)
	must(t, original, err)
	db := s.pools.Load().writer
	memorySQL(t, db, `ALTER TABLE memory_fts RENAME TO offline_fts`)
	if _, err := s.Browse(ctx, Browse{Text: new("--old")}); !errors.Is(err, errUnavailable) {
		t.Fatalf("missing index returned search results: %v", err)
	}
	if _, err := s.Create(ctx, "new", "--new", nil); !errors.Is(err, errUnavailable) {
		t.Fatalf("unindexed insert: %v", err)
	}
	if _, err := s.Update(ctx, original.ID, Patch{Content: new("--new")}); !errors.Is(err, errUnavailable) {
		t.Fatalf("unindexed edit: %v", err)
	}
	if err := s.Delete(ctx, original.ID); !errors.Is(err, errUnavailable) {
		t.Fatalf("unindexed delete: %v", err)
	}
	if p := memoryPage(t, s, Browse{}); len(p.Items) != 1 || p.Items[0].ID != original.ID {
		t.Fatalf("write escaped rollback: %+v", p)
	}
	memorySQL(t, db, `ALTER TABLE offline_fts RENAME TO memory_fts`)
	if p := memoryPage(t, s, Browse{Text: new("--old")}); len(p.Items) != 1 || p.Items[0].ID != original.ID {
		t.Fatalf("old index lost: %+v", p)
	}
	if _, err := s.Update(ctx, original.ID, Patch{Content: new("--new")}); err != nil {
		t.Fatal(err)
	}
	if p := memoryPage(t, s, Browse{Text: new("--new")}); len(p.Items) != 1 || p.Items[0].ID != original.ID {
		t.Fatalf("retry not searchable: %+v", p)
	}
}
