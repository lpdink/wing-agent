package app

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestCatalogBackfillRetriesLiveAndArchivedRowsAsOneBatch(t *testing.T) {
	ctx := t.Context()
	home := t.TempDir()
	metricsTestConfig(t, filepath.Join(home, "core", "config.yaml"), "")
	gateway, err := New(ctx, Options{
		WingHome: home, LogOutput: io.Discard,
		// Only the test should start backfill, after the rejection trigger is installed.
		Services: func(context.Context, Dependencies) Services { return Services{} },
	})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := gateway.Shutdown(ctx); err != nil {
			t.Error(err)
		}
	}()
	observer, db := gateway.metrics, gateway.db
	if observer.config() == nil || observer.store == nil || db == nil {
		t.Fatal("catalog backfill requires an operational gateway with session storage and wing.db")
	}
	store := observer.store
	const created = "2025-04-05T09:10:11"
	if err := store.SaveMetadata("parent", storage.Metadata{LastInteraction: new("2025-04-07T08:00:00")}); err != nil {
		t.Fatal(err)
	}
	log, err := store.OpenLog("parent")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"ts":"` + created + `"}`)}); err != nil {
		t.Fatal(err)
	}
	log.Seal()
	child := storage.Metadata{
		ParentSessionID: new("parent"), ModelID: new("current"),
		Creation: &storage.SessionCreation{CreatedAt: "2025-04-06T08:00:00", ModelID: new("original")},
	}
	if err := store.SaveMetadata("child", child); err != nil {
		t.Fatal(err)
	}
	if err := store.Archive("child", time.Now()); err != nil {
		t.Fatal(err)
	}
	query := func(sql string, dest ...any) {
		t.Helper()
		if err := db.WithConn(ctx, 0, func(q *sqlite.Queries) error {
			if len(dest) > 0 {
				return q.QueryRowContext(ctx, sql).Scan(dest...)
			}
			_, err := q.ExecContext(ctx, sql)
			return err
		}); err != nil {
			t.Fatal(err)
		}
	}
	query(`CREATE TRIGGER reject_child BEFORE INSERT ON session_catalog WHEN NEW.session_id='child'
		BEGIN SELECT RAISE(ABORT, 'catalog write failed'); END`)
	observer.backfillCatalog(ctx)
	var count int
	query("SELECT count(*) FROM session_catalog", &count)
	scrape := observer.registry.Render(metrics.Sources{})
	const success = `wing_background_job_last_success_timestamp_seconds{job="session-catalog"}`
	if count != 0 || !strings.Contains(scrape, `wing_background_job_failures_total{job="session-catalog"} 1`) || strings.Contains(scrape, success) {
		t.Fatalf("failed backfill: rows=%d, success=%t", count, strings.Contains(scrape, success))
	}
	query("DROP TRIGGER reject_child")
	observer.backfillCatalog(ctx)
	var source, stamp, parent, model string
	query(`SELECT created_source, created_ts FROM session_catalog WHERE session_id='parent'`, &source, &stamp)
	if source != "log" || stamp != created {
		t.Fatalf("parent created from %q at %q", source, stamp)
	}
	query(`SELECT parent_session_id, model_id FROM session_catalog WHERE session_id='child'`, &parent, &model)
	if parent != "parent" || model != "original" {
		t.Fatalf("archived child: parent=%q model=%q", parent, model)
	}
	if !strings.Contains(observer.registry.Render(metrics.Sources{}), success) {
		t.Fatal("repaired backfill did not report success")
	}
}

func TestCompressionJobReportsScanFailureThenRestoresReadableHistory(t *testing.T) {
	root := filepath.Join(t.TempDir(), "sessions")
	if err := os.WriteFile(root, []byte("not mounted"), 0o600); err != nil {
		t.Fatal(err)
	}
	store, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	registry := metrics.New(metrics.Options{})
	jobs := Dependencies{Storage: store, Logger: slog.New(slog.DiscardHandler), Metrics: &gatewayMetrics{registry: registry}}
	jobs.runArchiveCompression(t.Context())
	const success = `wing_background_job_last_success_timestamp_seconds{job="archive-compress"}`
	scrape := registry.Render(metrics.Sources{})
	if !strings.Contains(scrape, `wing_background_job_failures_total{job="archive-compress"} 1`) || strings.Contains(scrape, success) {
		t.Fatal("failed scan must record a failure without a successful tick")
	}
	if err := os.Remove(root); err != nil {
		t.Fatal(err)
	}
	const id = "restorable"
	if err := store.SaveMetadata(id, storage.Metadata{SessionName: new("archived")}); err != nil {
		t.Fatal(err)
	}
	record := coverageJSON(t, coverageFields{"role": "user", "content": strings.Repeat("a", 16<<10)})
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := log.AppendBatch([]json.RawMessage{record}); err != nil {
		t.Fatal(err)
	}
	log.Seal()
	if err := store.Archive(id, time.Now()); err != nil {
		t.Fatal(err)
	}
	jobs.runArchiveCompression(t.Context())
	if !strings.Contains(registry.Render(metrics.Sources{}), success) {
		t.Fatal("repaired scan did not publish success")
	}
	if _, err := os.Stat(filepath.Join(root, ".archive", id, "history.jsonl.gz")); err != nil {
		t.Fatal(err)
	}
	if err := store.Unarchive(id); err != nil {
		t.Fatal(err)
	}
	if data, err := os.ReadFile(filepath.Join(root, id, "history.jsonl")); err != nil || !bytes.Equal(data, append(record, '\n')) {
		t.Fatalf("restored %d bytes, want original history: %v", len(data), err)
	}
}
