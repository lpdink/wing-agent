package wake

import (
	"context"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestTimerSpecsAndWallTime(t *testing.T) {
	loc, err := time.LoadLocation("America/New_York")
	if err != nil {
		t.Fatal(err)
	}
	now := time.Date(2026, 3, 7, 8, 0, 0, 123000000, loc)
	cases := []struct {
		input, text string
		date        string
	}{
		{" in: 90m ", "in:1h30m", "2026-03-07T09:30:00.123-05:00"},
		{"every:１h30\u00a0m", "every:1h30m", "2026-03-07T09:30:00.123-05:00"},
		{"every:3600s", "every:1h", "2026-03-07T09:00:00.123-05:00"},
		{"daily:7:05", "daily:07:05", "2026-03-08T07:05:00-04:00"},
		{"daily:2:30", "daily:02:30", "2026-03-08T03:30:00-04:00"},
		{"at:2026-03-08 02:30", "at:2026-03-08T03:30:00", "2026-03-08T03:30:00-04:00"},
		{"at:2026-11-01T01:30", "at:2026-11-01T01:30:00", "2026-11-01T01:30:00-04:00"},
		{"at:20261101T013000.123456-0500", "at:2026-11-01T01:30:00.123000", "2026-11-01T01:30:00.123-05:00"},
		{"at:2026-W10-7T0730Z", "at:2026-03-08T03:30:00", "2026-03-08T03:30:00-04:00"},
		{"at:2026-03-08", "at:2026-03-08T00:00:00", "2026-03-08T00:00:00-05:00"},
	}
	for _, tc := range cases {
		t.Run(tc.input, func(t *testing.T) {
			spec, err := parseSpec(tc.input, loc)
			if err != nil || spec.text != tc.text {
				t.Fatalf("parse %q, %v", spec.text, err)
			}
			next, err := spec.first(now)
			if got := time.UnixMilli(next).In(loc).Format(time.RFC3339Nano); err != nil || got != tc.date {
				t.Fatalf("first fire %q, %v", got, err)
			}
		})
	}
	for _, input := range []string{"1m", "in:", "in:x10m", "in:1m 2s", "in:0s", "in:10m!", "in:999999999999999999999d", "fortnight:1d", "daily:25:00", "daily:7:5", "at:2026-02-29", "at:2026-W53-8", "at:2026-11-01T01:30Z01", "at:2026-11-01T01:30+24:00"} {
		if _, err := parseSpec(input, loc); err == nil {
			t.Errorf("accepted invalid spec %q", input)
		}
	}
}

func TestDailyDoesNotRescheduleIntoThePastDuringFold(t *testing.T) {
	loc, err := time.LoadLocation("America/New_York")
	if err != nil {
		t.Fatal(err)
	}
	now := time.Date(2026, 11, 1, 6, 15, 0, 0, time.UTC).In(loc)
	spec, err := parseSpec("daily:01:30", loc)
	if err != nil {
		t.Fatal(err)
	}
	next, err := spec.next(now)
	if got := time.UnixMilli(next).In(loc).Format(time.RFC3339); err != nil || got != "2026-11-01T01:30:00-05:00" {
		t.Fatalf("second occurrence %q, %v", got, err)
	}
}

func TestRecurringTimersUseEarliestRescheduleAndStopAfterQuota(t *testing.T) {
	ports := newSessions("parent")
	s, db, clock := testService(t, ports)
	req := timerRequest("parent", "every:1s", "repeat")
	req.Times = new(int64(2))
	repeat := create(t, s, req).Wake
	later := create(t, s, timerRequest("parent", "in:1d", "later")).Wake
	s.Start(t.Context())
	clock.advance(5 * time.Second)
	s.notify()
	first := receive(t, ports)
	if first.content != "[wing] scheduled wake (every:1s, #1)\n\nrepeat" {
		t.Fatalf("recurring first %q", first.content)
	}
	waitRow(t, s, repeat.ID, func(r Trigger) bool {
		return r.State == Active && r.FireCount == 1 && value(r.NextFireAtMS) == clock.now().Add(time.Second).UnixMilli()
	})
	// No scheduler notification here. A recurring deadline earlier than the
	// formerly next timer must wake the worker without a new API call.
	clock.advance(time.Second)
	second := receive(t, ports)
	if second.content != "[wing] scheduled wake (every:1s, #2)\n\nrepeat" || first.requestID == second.requestID {
		t.Fatalf("recurring second %+v", second)
	}
	waitRow(t, s, repeat.ID, func(r Trigger) bool { return r.State == Done && r.FireCount == 2 && r.NextFireAtMS == nil })
	waitRow(t, s, later.ID, func(r Trigger) bool { return r.State == Active && r.FireCount == 0 })
	bad := create(t, s, timerRequest("parent", "in:1s", "invalid stored spec")).Wake
	execSQL(t, db, "UPDATE wake_trigger SET spec = 'invalid' WHERE id = ?", bad.ID)
	clock.advance(time.Second)
	s.notify()
	waitRow(t, s, bad.ID, func(r Trigger) bool {
		return r.State == Failed && r.FireCount == 0 && r.NextFireAtMS == nil && strings.Contains(value(r.LastError), "invalid wake spec")
	})
	noPost(t, ports)
}

type timedMaterialization struct {
	*fakeSessions
	clock *testClock
}

func (p timedMaterialization) EnsureDurable(ctx context.Context, id string) error {
	p.clock.advance(25 * time.Millisecond)
	return p.fakeSessions.EnsureDurable(ctx, id)
}

func TestTimerCreationAndFirstDeadlineShareClockAcrossMaterialization(t *testing.T) {
	clock := &testClock{}
	clock.ms.Store(time.Date(2026, 3, 1, 12, 0, 0, 0, time.UTC).UnixMilli())
	db := openDB(t, filepath.Join(t.TempDir(), "wing.db"))
	s := New(db, timedMaterialization{fakeSessions: newSessions("parent"), clock: clock}, quietOptions(clock))
	for _, spec := range []string{"in:90m", "every:90m"} {
		before := clock.now()
		wake := create(t, s, timerRequest("parent", spec, "test")).Wake
		const layout = "2006-01-02T15:04:05.999999"
		created, err := time.Parse(layout, value(wake.CreatedAt))
		if err != nil {
			t.Fatal(err)
		}
		next, err := time.Parse(layout, value(wake.NextFireAt))
		if err != nil {
			t.Fatal(err)
		}
		if !created.Equal(before) || next.Sub(created) != 90*time.Minute || clock.now().Sub(created) != 25*time.Millisecond {
			t.Fatalf("%s: created=%s next=%s after_materialization=%s", spec, created, next, clock.now())
		}
	}
}
