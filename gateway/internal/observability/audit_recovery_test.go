package observability

import (
	"bytes"
	"context"
	"errors"
	"log/slog"
	"reflect"
	"strings"
	"sync"
	"testing"
	"testing/synctest"
	"time"
)

func TestUsageBarrierTimeoutDoesNotAbandonAcceptedAudit(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := t.Context()
		at := time.Now()
		seed, path := openLedger(t, at)
		if err := seed.EnsureUsageRollup(ctx, false); err != nil {
			t.Fatal(err)
		}
		writeSQL(t, seed, `CREATE TRIGGER reject_projection BEFORE INSERT ON usage_rollup
			WHEN NEW.llm_calls > 0 BEGIN SELECT RAISE(ROLLBACK, 'forced rollback'); END`)

		// Hold recovery after the rollback, before the writer can retry the fact.
		resume := make(chan struct{})
		release := sync.OnceFunc(func() { close(resume) })
		failures := make(chan string, 2)
		ledger := NewLedger(seed.db, LedgerOptions{AsyncAudit: true, DatabaseFailure: func(kind string) {
			select {
			case failures <- kind:
			default:
				t.Errorf("extra failure: %s", kind)
			}
			if kind == "write_failed" {
				<-resume
			}
		}})
		defer func() {
			release()
			if err := ledger.CloseAudit(ctx); err != nil {
				t.Error(err)
			}
		}()
		ledger.RecordLLMCall(ctx, LLMCall{Attribution: Attribution{At: at, SessionID: ptr("pending")}, Model: "model", PromptTokens: 71})
		short, cancel := context.WithTimeout(ctx, time.Second)
		defer cancel()
		if _, err := ledger.Report(short, UsageQuery{}, nil); !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("caller deadline: %v", err)
		}
		if _, err := ledger.Report(ctx, UsageQuery{}, nil); !errors.Is(err, ErrAuditUnavailable) {
			t.Fatalf("audit deadline: %v", err)
		}
		if len(failures) != 2 {
			t.Fatalf("failure count = %d", len(failures))
		}
		if first, second := <-failures, <-failures; first != "write_failed" || second != "audit_unavailable" {
			t.Fatalf("failures = %q, %q", first, second)
		}
		requireRows(t, path, `SELECT COUNT(*) FROM audit_llm_call`, [][]any{{int64(0)}})
		writeSQL(t, seed, `DROP TRIGGER reject_projection`)
		release()
		report, err := ledger.Report(ctx, UsageQuery{Since: ptr("all")}, nil)
		if err != nil || report.Totals != (Measures{Sessions: 1, LLMCalls: 1, PromptTokens: 71}) {
			t.Fatalf("after retry: %+v, %v", report, err)
		}
		requireRows(t, path, `SELECT built FROM usage_rollup_meta`, [][]any{{int64(1)}})
		ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: "pending"})
		if err := ledger.CloseAudit(ctx); err != nil {
			t.Fatal(err)
		}
		if len(failures) != 0 {
			t.Fatalf("unexpected failure after recovery: %s", <-failures)
		}
		requireRows(t, path, `SELECT SUM(llm_calls), SUM(prompt_tokens), SUM(user_messages) FROM usage_rollup`, [][]any{{int64(1), int64(71), int64(1)}})
	})
}

func TestUsageRetriesLiveFactsWhenBuiltProjectionIsUnreadable(t *testing.T) {
	ctx := t.Context()
	at := time.Date(2026, 3, 4, 12, 0, 0, 0, time.Local)
	ledger, path := openLedger(t, at)
	ledger.RecordLLMCall(ctx, LLMCall{Attribution: Attribution{At: at, SessionID: ptr("child")}, Model: "a", PromptTokens: 61})
	ledger.RecordLLMCall(ctx, LLMCall{Attribution: Attribution{At: at, SessionID: ptr("outside")}, Model: "a", PromptTokens: 103})
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "child", ParentSessionID: ptr("root")})
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "root"})
	query := UsageQuery{Since: ptr("all"), SessionID: ptr("root"), Tree: true, GroupBy: ptr(BySession)}
	baseline, err := ledger.Report(ctx, query, nil)
	if err != nil || baseline.Totals.PromptTokens != 61 || len(baseline.Rows) != 2 {
		t.Fatalf("baseline: %+v, %v", baseline, err)
	}
	var failures []string
	ledger.dbFailure = func(kind string) { failures = append(failures, kind) }
	// Earliest-day lookup succeeds, but the rollup sum overflows SQLite's signed integer.
	writeSQL(t, ledger, `INSERT INTO usage_rollup(day,session_id,model,prompt_tokens) VALUES('2026-03-02','child','bogus',9223372036854775807)`)
	fallback, err := ledger.Report(ctx, query, nil)
	if err != nil || !reflect.DeepEqual(fallback, baseline) || !reflect.DeepEqual(failures, []string{"write_failed"}) {
		t.Fatalf("fallback = %+v, %v, failures %v", fallback, err, failures)
	}
	requireRows(t, path, `SELECT session_id, prompt_tokens FROM audit_llm_call ORDER BY session_id`, [][]any{
		{"child", int64(61)}, {"outside", int64(103)},
	})
	if err := ledger.EnsureUsageRollup(ctx, true); err != nil {
		t.Fatal(err)
	}
	recovered, err := ledger.Report(ctx, query, nil)
	if err != nil || !reflect.DeepEqual(recovered, baseline) || len(failures) != 1 {
		t.Fatalf("recovered = %+v, %v, failures %v", recovered, err, failures)
	}
}

func TestCatalogRetryAfterInterruptedArchiveRead(t *testing.T) {
	ledger, path := openLedger(t, time.Now())
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	attempts := 0
	archive := CatalogCandidate{
		CatalogSession: CatalogSession{SessionID: "disk-id"},
		LoadDetails: func(ctx context.Context) (CatalogSession, string, error) {
			attempts++
			switch attempts {
			case 1:
				cancel()
				return CatalogSession{}, "", ctx.Err()
			case 2:
				return CatalogSession{}, "", errors.New("damaged metadata")
			default:
				return CatalogSession{SessionID: "noncanonical", CreatedAt: "2026-01-02T03:04:05+00:00", ParentSessionID: ptr("live")}, "2026-02-20", nil
			}
		},
	}
	entries := func(yield func(CatalogCandidate, error) bool) {
		if yield(CatalogCandidate{CatalogSession: CatalogSession{SessionID: "live"}, LastInteraction: "2026-01-01"}, nil) {
			yield(archive, nil)
		}
	}
	if count, err := ledger.BackfillCatalog(ctx, entries); count != 0 || !errors.Is(err, context.Canceled) {
		t.Fatalf("interrupted batch = %d, %v", count, err)
	}
	requireRows(t, path, `SELECT COUNT(*) FROM session_catalog`, [][]any{{int64(0)}})
	var warnings bytes.Buffer
	ledger.log = slog.New(slog.NewTextHandler(&warnings, &slog.HandlerOptions{Level: slog.LevelWarn}))
	if count, err := ledger.BackfillCatalog(t.Context(), entries); count != 1 || err != nil {
		t.Fatalf("damaged archive = %d, %v", count, err)
	}
	if log := warnings.String(); !strings.Contains(log, "session_catalog: cannot read session metadata") ||
		!strings.Contains(log, "session_id=disk-id") || !strings.Contains(log, "damaged metadata") {
		t.Fatalf("missing archive warning: %q", log)
	}
	requireRows(t, path, `SELECT session_id FROM session_catalog`, [][]any{{"live"}})
	if count, err := ledger.BackfillCatalog(t.Context(), entries); count != 1 || err != nil {
		t.Fatalf("repaired archive = %d, %v", count, err)
	}
	requireRows(t, path, `SELECT session_id, parent_session_id, created_ts, created_source FROM session_catalog WHERE session_id <> 'live'`,
		[][]any{{"disk-id", "live", "2026-01-02T03:04:05+00:00", "create"}})
}
