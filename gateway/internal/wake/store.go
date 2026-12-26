package wake

import (
	"context"
	"database/sql"
	"errors"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

const columns = `id, kind, target_session_id, source_session_id, on_events, spec,
 next_fire_at_ms, remaining_done, prompt, state, fire_count, last_fire_at_ms,
 last_error, created_at_ms, created_by`

const selectTrigger = "SELECT " + columns + " FROM wake_trigger "

type store struct{ db DB }

func (s store) ready(ctx context.Context) error {
	if s.db == nil {
		return ErrUnavailable
	}
	return s.db.WithConn(ctx, 0, func(conn *sqlite.Queries) error {
		var exists bool
		return conn.QueryRowContext(ctx, "SELECT EXISTS (SELECT 1 FROM wake_trigger)").Scan(&exists)
	})
}

func scanTrigger(row interface{ Scan(...any) error }) (Trigger, error) {
	var t Trigger
	err := row.Scan(&t.ID, &t.Kind, &t.TargetSessionID, &t.SourceSessionID, &t.OnEvents,
		&t.Spec, &t.NextFireAtMS, &t.RemainingDone, &t.Prompt, &t.State, &t.FireCount,
		&t.LastFireAtMS, &t.LastError, &t.CreatedAtMS, &t.CreatedBy)
	return t, err
}

func (s store) query(ctx context.Context, where string, args ...any) ([]Trigger, error) {
	if s.db == nil {
		return nil, ErrUnavailable
	}
	var found []Trigger
	err := s.db.WithConn(ctx, 0, func(conn *sqlite.Queries) error {
		rows, err := conn.QueryContext(ctx, selectTrigger+where, args...)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			t, err := scanTrigger(rows)
			if err != nil {
				return err
			}
			found = append(found, t)
		}
		return rows.Err()
	})
	return found, err
}

func (s store) get(ctx context.Context, id int64) (Trigger, error) {
	var t Trigger
	err := s.db.WithConn(ctx, 0, func(conn *sqlite.Queries) error {
		var err error
		t, err = scanTrigger(conn.QueryRowContext(ctx, selectTrigger+"WHERE id = ?", id))
		return err
	})
	return t, err
}

func (s store) register(ctx context.Context, t Trigger, explicitTimes *int64, cycleGuard bool) (Trigger, bool, error) {
	var saved Trigger
	created := false
	err := s.db.WithTx(ctx, 0, func(tx *sqlite.Queries) error {
		if t.Kind == Session {
			if cycleGuard {
				if err := rejectCycle(ctx, tx, value(t.SourceSessionID), t.TargetSessionID); err != nil {
					return err
				}
			}
			old, err := scanTrigger(tx.QueryRowContext(ctx, selectTrigger+`WHERE state = 'active'
 AND kind = 'session' AND source_session_id = ? AND target_session_id = ? AND on_events = ?
 ORDER BY id DESC LIMIT 1`, t.SourceSessionID, t.TargetSessionID, t.OnEvents))
			if err == nil {
				saved, err = scanTrigger(tx.QueryRowContext(ctx, `UPDATE wake_trigger
 SET remaining_done = COALESCE(?, remaining_done), prompt = COALESCE(?, prompt), last_error = NULL
 WHERE id = ? RETURNING `+columns, explicitTimes, t.Prompt, old.ID))
				return err
			}
			if !errors.Is(err, sql.ErrNoRows) {
				return err
			}
		}
		created = true
		var err error
		saved, err = scanTrigger(tx.QueryRowContext(ctx, `INSERT INTO wake_trigger
 (kind, target_session_id, source_session_id, on_events, spec, next_fire_at_ms,
  remaining_done, prompt, created_at_ms, created_by)
 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING `+columns,
			t.Kind, t.TargetSessionID, t.SourceSessionID, t.OnEvents, t.Spec, t.NextFireAtMS,
			t.RemainingDone, t.Prompt, t.CreatedAtMS, t.CreatedBy))
		return err
	})
	return saved, created, err
}

// UNION visits each reachable ID once, including in explicitly armed cycles.
func rejectCycle(ctx context.Context, tx *sqlite.Queries, source, target string) error {
	const cycle = `WITH RECURSIVE reach(sid) AS (
 VALUES (?) UNION
 SELECT w.target_session_id FROM reach AS r CROSS JOIN wake_trigger AS w ON w.source_session_id = r.sid
 WHERE w.state = 'active' AND w.kind = 'session'
 ) SELECT EXISTS (SELECT 1 FROM reach WHERE sid = ?), EXISTS (
 SELECT 1 FROM wake_trigger WHERE state = 'active' AND kind = 'session' AND source_session_id = ? AND target_session_id = ?
 )`
	var closesCycle, armed bool
	if err := tx.QueryRowContext(ctx, cycle, target, source, source, target).Scan(&closesCycle, &armed); err != nil {
		return err
	}
	if !closesCycle {
		return nil
	}
	var suffix string
	if armed {
		suffix = "; the existing subscription stays armed"
	}
	return errorf(ErrCycle, "active wakes already lead %s back to %s; arming %s → %s would loop them%s", target, source, source, target, suffix)
}

func (s store) cancel(ctx context.Context, id int64) (bool, error) {
	if s.db == nil {
		return false, ErrUnavailable
	}
	var canceled bool
	err := s.db.WithTx(ctx, 0, func(tx *sqlite.Queries) error {
		var state string
		if err := tx.QueryRowContext(ctx, "SELECT state FROM wake_trigger WHERE id = ?", id).Scan(&state); err != nil {
			return err
		}
		if state != Active {
			return nil
		}
		result, err := tx.ExecContext(ctx, `UPDATE wake_trigger SET state = 'canceled', next_fire_at_ms = NULL
 WHERE id = ? AND state = 'active'`, id)
		count, err := rowsAffected(result, err)
		if err == nil && count != 1 {
			return errors.New("active wake row was not updated")
		}
		canceled = count == 1
		return err
	})
	return canceled && err == nil, err
}

func (s store) update(ctx context.Context, query string, args ...any) (int64, error) {
	if s.db == nil {
		return 0, ErrUnavailable
	}
	var count int64
	err := s.db.WithTx(ctx, 0, func(tx *sqlite.Queries) error {
		result, err := tx.ExecContext(ctx, query, args...)
		count, err = rowsAffected(result, err)
		return err
	})
	if err != nil {
		return 0, err
	}
	return count, nil
}

func rowsAffected(result sql.Result, err error) (int64, error) {
	if err != nil {
		return 0, err
	}
	return result.RowsAffected()
}

func (s store) cancelForSession(ctx context.Context, id string) ([]int64, error) {
	if s.db == nil {
		return nil, nil
	}
	const matching = " WHERE state = 'active' AND (source_session_id = ? OR target_session_id = ?)"
	var canceled []int64
	err := s.db.WithTx(ctx, 0, func(tx *sqlite.Queries) error {
		var matched int
		if err := tx.QueryRowContext(ctx, "SELECT COUNT(*) FROM wake_trigger"+matching, id, id).Scan(&matched); err != nil {
			return err
		}
		if matched == 0 {
			return nil
		}
		rows, err := tx.QueryContext(ctx, `UPDATE wake_trigger SET state = 'canceled', next_fire_at_ms = NULL`+matching+" RETURNING id", id, id)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var canceledID int64
			if err := rows.Scan(&canceledID); err != nil {
				return err
			}
			canceled = append(canceled, canceledID)
		}
		if err := rows.Err(); err != nil {
			return err
		}
		if len(canceled) != matched {
			return errors.New("archive left active wake rows")
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	return canceled, nil
}

func (s store) recordFire(ctx context.Context, id, ms, decrement int64, next *int64) (int64, error) {
	return s.update(ctx, `UPDATE wake_trigger SET fire_count = fire_count + 1, last_fire_at_ms = ?1,
 remaining_done = remaining_done - ?2,
 next_fire_at_ms = CASE WHEN remaining_done - ?2 <= 0 THEN NULL ELSE ?3 END,
 state = CASE WHEN remaining_done - ?2 <= 0 THEN 'done' ELSE 'active' END
 WHERE id = ?4 AND state = 'active'`, ms, decrement, next, id)
}

func (s store) fail(ctx context.Context, id int64, reason string) (int64, error) {
	return s.update(ctx, `UPDATE wake_trigger SET state = 'failed', last_error = ?, next_fire_at_ms = NULL
 WHERE id = ? AND state = 'active'`, reason, id)
}

func (s store) reschedule(ctx context.Context, id, ms int64) (int64, error) {
	return s.update(ctx, `UPDATE wake_trigger SET next_fire_at_ms = ? WHERE id = ? AND state = 'active'`, ms, id)
}

// timerSchedule reads only the due IDs and the first future deadline. Slots
// excluded after a lost write are filtered without SQLite parameter limits.
func (s store) timerSchedule(ctx context.Context, cutoff int64, stalled map[int64]struct{}, limit int) ([]int64, *int64, error) {
	var ids []int64
	var next *int64
	err := s.db.WithConn(ctx, 0, func(conn *sqlite.Queries) error {
		rows, err := conn.QueryContext(ctx, `SELECT id, next_fire_at_ms FROM wake_trigger
 WHERE state = 'active' AND kind = 'timer' AND next_fire_at_ms IS NOT NULL
 ORDER BY next_fire_at_ms, id`)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var id, due int64
			if err := rows.Scan(&id, &due); err != nil {
				return err
			}
			if _, excluded := stalled[id]; excluded {
				continue
			}
			if due > cutoff {
				next = &due
				break
			}
			ids = append(ids, id)
			if len(ids) == limit {
				break
			}
		}
		return rows.Err()
	})
	return ids, next, err
}

func (s store) doneSources(ctx context.Context, stalled map[int64]struct{}) (map[string][]string, error) {
	upstream := make(map[string][]string)
	err := s.db.WithConn(ctx, 0, func(conn *sqlite.Queries) error {
		rows, err := conn.QueryContext(ctx, `SELECT id, source_session_id, target_session_id FROM wake_trigger
 WHERE state = 'active' AND kind = 'session'
 AND source_session_id IS NOT NULL AND on_events IN ('done', 'done,ask') ORDER BY id`)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var id int64
			var source, target string
			if err := rows.Scan(&id, &source, &target); err != nil {
				return err
			}
			if _, excluded := stalled[id]; !excluded {
				upstream[target] = append(upstream[target], source)
			}
		}
		return rows.Err()
	})
	return upstream, err
}

func (s store) list(ctx context.Context, includeFinished bool) ([]Trigger, error) {
	if includeFinished {
		return s.query(ctx, "ORDER BY id DESC")
	}
	return s.query(ctx, "WHERE state = 'active' ORDER BY id DESC")
}

func (s store) activeForSource(ctx context.Context, id string) ([]Trigger, error) {
	return s.query(ctx, `WHERE state = 'active' AND kind = 'session' AND source_session_id = ? ORDER BY id`, id)
}

func (s store) normalize(ctx context.Context, changes []Trigger) error {
	return s.db.WithTx(ctx, 0, func(q *sqlite.Queries) error {
		for _, t := range changes {
			if _, err := q.ExecContext(ctx, `UPDATE wake_trigger SET source_session_id = ?, target_session_id = ?
 WHERE state = 'active' AND id = ?`, t.SourceSessionID, t.TargetSessionID, t.ID); err != nil {
				return err
			}
		}
		// The newest active subscription is the row that a Python refresh
		// would select. Preserve its original quota, content and provenance.
		_, err := q.ExecContext(ctx, `UPDATE wake_trigger AS older SET state = 'canceled', next_fire_at_ms = NULL
 WHERE older.state = 'active' AND older.kind = 'session' AND EXISTS (
     SELECT 1 FROM wake_trigger AS newer
     WHERE newer.state = 'active' AND newer.kind = 'session' AND newer.id > older.id
       AND newer.target_session_id = older.target_session_id AND newer.source_session_id = older.source_session_id
       AND newer.on_events = older.on_events)`)
		return err
	})
}
