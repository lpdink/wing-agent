package wake

import (
	"context"
	"errors"
	"path/filepath"
	"strings"
	"testing"
	"testing/synctest"
	"time"
)

func TestAcceptedTimerCannotSettleBehindBlockedCancellation(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		db := &blockedWrite{
			DB:      openDB(t, filepath.Join(t.TempDir(), "wing.db")),
			entered: make(chan struct{}), release: make(chan struct{}),
		}
		ports := newSessions("parent")
		entered, release := make(chan struct{}), make(chan struct{})
		ports.post = func(ctx context.Context, m message) error {
			close(entered)
			select {
			case <-release:
				return nil
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		s := New(db, ports, quietOptions(&testClock{}))
		due := create(t, s, timerRequest("parent", "at:1970-01-01", "due")).Wake
		future := create(t, s, timerRequest("parent", "every:1h", "later")).Wake
		s.Start(t.Context())
		await(t, entered)
		db.armed.Store(true)
		canceled := make(chan error, 1)
		go func() {
			_, err := s.Cancel(t.Context(), future.ID)
			canceled <- err
		}()
		await(t, db.entered)
		short, expire := context.WithTimeout(t.Context(), time.Second)
		_, createErr := createRequest(s, short, timerRequest("parent", "in:1m", "replacement"), "gateway")
		expire()
		close(release)
		if m := receive(t, ports); !strings.HasSuffix(m.content, "\n\ndue") {
			t.Fatalf("unexpected post: %+v", m)
		}
		// Virtual time advances through the settlement budget while the other write owns admission.
		ctx, cancel := context.WithTimeout(t.Context(), 2*implicitShutdown)
		defer cancel()
		err := s.Stop(ctx)
		close(db.release)
		if cancelErr := <-canceled; cancelErr != nil {
			t.Fatal(cancelErr)
		}
		if !errors.Is(createErr, context.DeadlineExceeded) {
			t.Fatalf("replacement should expire before admission: %v", createErr)
		}
		if !errors.Is(err, ErrUnsettled) || !errors.Is(err, context.DeadlineExceeded) || !strings.Contains(err.Error(), "record fire") {
			t.Fatalf("shutdown lost settlement failure: %v", err)
		}
		if got := s.Metrics(); got.WriteLost != 1 || got.Timer != (DeliveryCounts{Delivered: 1}) {
			t.Fatalf("post was accepted but not recorded: %+v", got)
		}
		rows := s.List(t.Context(), true)
		if len(rows) != 2 || rows[0].ID != future.ID || rows[0].State != Canceled || rows[0].NextFireAtMS != nil ||
			rows[1].ID != due.ID || rows[1].State != Active || rows[1].FireCount != 0 || rows[1].LastFireAtMS != nil {
			t.Fatalf("crossed settlements: %+v", rows)
		}
	})
}

func TestUnreadableSettlementStallsTimerUntilExplicitCancellation(t *testing.T) {
	ports := newSessions("parent")
	s, db, clock := testService(t, ports)
	due := create(t, s, timerRequest("parent", "in:1m", "unconfirmed")).Wake
	// A zero-row update requires checking whether a concurrent cancellation won.
	execSQL(t, db, `CREATE TRIGGER lose_fire BEFORE UPDATE OF fire_count ON wake_trigger BEGIN
 UPDATE wake_trigger SET remaining_done = 'unreadable' WHERE id = OLD.id;
 SELECT RAISE(IGNORE); END`)
	clock.advance(time.Minute)
	s.Start(t.Context())
	if m := receive(t, ports); !strings.HasSuffix(m.content, "\n\nunconfirmed") {
		t.Fatalf("wrong timer: %+v", m)
	}
	waitFor(t, func() bool { return s.Metrics().WriteLost == 1 })
	execSQL(t, db, "DROP TRIGGER lose_fire")
	execSQL(t, db, "UPDATE wake_trigger SET remaining_done = 1 WHERE id = ?", due.ID)
	next := create(t, s, timerRequest("parent", "in:1m", "healthy")).Wake
	clock.advance(time.Minute)
	s.notify()
	waitRow(t, s, next.ID, func(r Trigger) bool { return r.State == Done })
	stop(t, s)
	if m := receive(t, ports); !strings.HasSuffix(m.content, "\n\nhealthy") {
		t.Fatalf("retried ambiguous delivery: %+v", m)
	}
	noPost(t, ports)
	if ok, err := s.Cancel(t.Context(), due.ID); !ok || err != nil {
		t.Fatalf("cancel unconfirmed timer: %v, %v", ok, err)
	}
	if row, err := s.store.get(t.Context(), due.ID); err != nil || row.State != Canceled || row.NextFireAtMS != nil || row.FireCount != 0 {
		t.Fatalf("unconfirmed post counted or still scheduled: %+v, %v", row, err)
	}
}

func TestColdArchiveCancellationCanBeRetriedAfterTableRecovery(t *testing.T) {
	ports := newSessions("child", "parent")
	seed, db, clock := testService(t, ports)
	create(t, seed, sessionRequest("child", "parent"))
	create(t, seed, timerRequest("parent", "in:1m", "must not replay"))
	s := New(db, ports, quietOptions(clock))
	execSQL(t, db, "ALTER TABLE wake_trigger RENAME TO unavailable")
	if n := s.CancelForSession(t.Context(), "parent"); n != 0 || s.Metrics().WriteLost != 1 {
		t.Fatalf("reported uncommitted cancellations: %d, %+v", n, s.Metrics())
	}
	execSQL(t, db, "ALTER TABLE unavailable RENAME TO wake_trigger")
	interrupted, cancel := context.WithCancel(t.Context())
	cancel()
	if n := s.CancelForSession(interrupted, "parent"); n != 0 || s.Metrics().WriteLost != 1 {
		t.Fatalf("canceled request counted as another lost write: %d, %+v", n, s.Metrics())
	}
	if _, err := createRequest(s, interrupted, timerRequest("parent", "in:1m", "stale"), "gateway"); !errors.Is(err, context.Canceled) {
		t.Fatalf("interrupted create reported storage failure: %v", err)
	}
	if n := s.CancelForSession(t.Context(), "parent"); n != 2 {
		t.Fatalf("retry canceled %d triggers", n)
	}
	rows := s.List(t.Context(), true)
	if len(rows) != 2 {
		t.Fatalf("expected both archived triggers in history: %+v", rows)
	}
	for _, row := range rows {
		if row.State != Canceled || row.NextFireAtMS != nil || row.FireCount != 0 {
			t.Fatalf("unexpected archived wake: %+v", row)
		}
	}
}
