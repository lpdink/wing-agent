package app

import (
	"context"
	"database/sql/driver"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	driverSQLite "modernc.org/sqlite"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/observability"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

var auditTestFunctionID atomic.Uint64

func TestUsageReportsAuditTimeoutAndRecovers(t *testing.T) {
	core := t.TempDir()
	ctx := t.Context()
	entered := make(chan struct{})
	release := make(chan struct{})
	unblock := sync.OnceFunc(func() { close(release) })
	name := fmt.Sprintf("wing_test_audit_hold_%d", auditTestFunctionID.Add(1))
	if err := driverSQLite.RegisterScalarFunction(name, 0, func(*driverSQLite.FunctionContext, []driver.Value) (driver.Value, error) {
		close(entered)
		<-release
		return int64(0), nil
	}); err != nil {
		t.Fatal(err)
	}
	db, err := sqlite.Open(ctx, filepath.Join(core, "wing.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if err := db.WithConn(ctx, 0, func(q *sqlite.Queries) error {
		_, err := q.ExecContext(ctx, fmt.Sprintf(`CREATE TRIGGER hold_audit BEFORE INSERT ON audit_user_message
			BEGIN SELECT %s(); END`, name))
		return err
	}); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(core, "config.yaml")
	gateway := &App{ctx: ctx, path: path, logger: slog.New(slog.DiscardHandler), db: db}
	gateway.state.Store(&state{config: metricsTestConfig(t, path, "")})
	observer := gateway.newMetrics(time.Now(), "", nil)
	defer observer.close(context.Background())
	defer unblock()
	wire := httpapi.New(httpapi.Options{Register: observer.register})
	observer.ledger.RecordUserMessage(ctx, observability.UserMessage{At: time.Now(), SessionID: "held"})
	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("writer never entered the SQLite statement")
	}
	out := httptest.NewRecorder()
	wire.ServeHTTP(out, httptest.NewRequest(http.MethodGet, "/api/usage", nil))
	if out.Code != http.StatusServiceUnavailable || !strings.Contains(out.Body.String(), `"detail":"audit flush timed out"`) {
		t.Fatalf("usage during a stalled write: %d: %s", out.Code, out.Body)
	}
	out = httptest.NewRecorder()
	wire.ServeHTTP(out, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	if !strings.Contains(out.Body.String(), `wing_errors_total{component="db",kind="audit_unavailable"} 1`) {
		t.Fatal("audit flush failure was not counted")
	}
	unblock()
	report, err := observer.ledger.Report(ctx, observability.UsageQuery{}, nil)
	if err != nil || report.Totals.UserMessages != 1 {
		t.Fatalf("usage after the accepted write: %+v, %v", report.Totals, err)
	}
}
