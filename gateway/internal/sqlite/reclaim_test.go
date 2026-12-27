package sqlite

import (
	"errors"
	"os"
	"path/filepath"
	"testing"
)

func TestReclaimRetriesCheckpointAfterReaderReleasesSnapshot(t *testing.T) {
	ctx := t.Context()
	path := filepath.Join(t.TempDir(), "wing.db")
	db, err := Open(ctx, path)
	must(t, err)
	defer db.Close()
	peer := rawDB(t, path)
	// Free 65 MiB to exceed reclaimMinBytes (64 MiB) and the 25% free-page threshold.
	// Checkpoint before holding an old read snapshot across VACUUM.
	_, err = peer.ExecContext(ctx, `CREATE TABLE payload(data BLOB);
		WITH RECURSIVE sizes(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM sizes WHERE n<65)
		INSERT INTO payload SELECT zeroblob(1048576) FROM sizes;
		DROP TABLE payload;
		PRAGMA wal_checkpoint(TRUNCATE);`)
	must(t, err)
	before, err := os.Stat(path)
	must(t, err)
	if before.Size() < reclaimMinBytes {
		t.Fatalf("database only %d bytes before reclaim", before.Size())
	}
	reader, err := peer.BeginTx(ctx, nil)
	must(t, err)
	defer reader.Rollback()
	count := func() int {
		t.Helper()
		var n int
		must(t, reader.QueryRowContext(ctx, `SELECT count(*) FROM audit_user_message`).Scan(&n))
		return n
	}
	if n := count(); n != 0 {
		t.Fatalf("initial reader sees %d messages", n)
	}
	must(t, db.WithTx(ctx, 0, func(q *Queries) error {
		_, err := q.ExecContext(ctx, `INSERT INTO audit_user_message(ts_ms,ts,session_id) VALUES(1,'1970-01-01T00:00:00','saved')`)
		return err
	}))
	if got, err := db.ReclaimFreePages(ctx); got != nil || !errors.Is(err, ErrCheckpointBusy) {
		t.Fatalf("reclaim with reader = %+v, %v", got, err)
	}
	if n := count(); n != 0 {
		t.Fatalf("reader snapshot changed to %d messages", n)
	}
	must(t, reader.Rollback())
	got, err := db.ReclaimFreePages(ctx)
	must(t, err)
	after, err := os.Stat(path)
	must(t, err)
	if got == nil || got.FreePagesBefore != 0 || got.FreePagesAfter == nil || *got.FreePagesAfter != 0 ||
		got.BytesBefore != before.Size() || got.BytesAfter != after.Size() || got.BytesBefore-got.BytesAfter < reclaimMinBytes {
		t.Fatalf("checkpoint retry = %+v, file %d -> %d", got, before.Size(), after.Size())
	}
	var sid string
	must(t, peer.QueryRowContext(ctx, `SELECT session_id FROM audit_user_message`).Scan(&sid))
	if sid != "saved" {
		t.Errorf("committed message belongs to %q", sid)
	}
	if next, err := db.ReclaimFreePages(ctx); next != nil || err != nil {
		t.Fatalf("already reclaimed: %+v, %v", next, err)
	}
}
