package wake

import (
	"errors"
	"strings"
	"testing"
)

func TestGuardSerializesOppositeRegistrationsAndPreservesExplicitEdge(t *testing.T) {
	s, _, _ := testService(t, newSessions("a", "b"))
	start := make(chan struct{})
	result := make(chan error, 2)
	for _, ends := range [][2]string{{"a", "b"}, {"b", "a"}} {
		go func() {
			<-start
			_, err := s.Create(t.Context(), Registration{Kind: Session, SourceSessionID: &ends[0], TargetSessionID: ends[1], CycleGuard: true}, "test")
			result <- err
		}()
	}
	close(start)
	var accepted, rejected int
	for range 2 {
		if err := <-result; err == nil {
			accepted++
		} else if errors.Is(err, ErrCycle) {
			rejected++
		} else {
			t.Fatal(err)
		}
	}
	rows := s.List(t.Context(), false)
	if accepted != 1 || rejected != 1 || len(rows) != 1 {
		t.Fatalf("accepted %d rejected %d rows %v", accepted, rejected, rows)
	}
	reverse := Registration{
		Kind: Session, SourceSessionID: &rows[0].TargetSessionID, TargetSessionID: *rows[0].SourceSessionID,
		Times: new(int64(2)), Prompt: new("keep this quota and prompt"),
	}
	explicit, err := s.Create(t.Context(), reverse, "test")
	if err != nil || !explicit.Created {
		t.Fatalf("explicit edge: %+v, %v", explicit, err)
	}
	reverse.CycleGuard, reverse.Times, reverse.Prompt = true, new(int64(3)), new("discard this update")
	if _, err := s.Create(t.Context(), reverse, "test"); !errors.Is(err, ErrCycle) || !strings.Contains(err.Error(), "stays armed") {
		t.Fatalf("guarded refresh: %v", err)
	}
	saved, err := s.store.get(t.Context(), explicit.Trigger.ID)
	if err != nil || saved.State != Active || value(saved.Prompt) != "keep this quota and prompt" || value(saved.RemainingDone) != 2 || s.Metrics().CyclesRejected != 2 {
		t.Fatalf("retained edge: %+v, %v, counters %+v", saved, err, s.Metrics())
	}
}
