package session

import (
	"context"
	"errors"
)

// LiveStats is the state of the loaded working set, including drafts.
type LiveStats struct {
	Idle     int
	Working  int
	Waiting  int
	AsksOpen int
}

// LiveStats reads each owner's current status and waiter count without going
// through filesystem summaries or holding the registry lock during actor reads.
func (s *Service) LiveStats(ctx context.Context) (LiveStats, error) {
	var total LiveStats
	for _, owner := range s.owners() {
		stats, err := invoke(ctx, owner, func(st *state) (LiveStats, error) {
			var stats LiveStats
			if st.closing {
				return stats, ErrClosed
			}
			switch st.status() {
			case "idle":
				stats.Idle = 1
			case "working":
				stats.Working = 1
			case "waiting":
				stats.Waiting = 1
			}
			stats.AsksOpen = len(st.questions)
			return stats, nil
		})
		if err != nil {
			if errors.Is(err, ErrClosed) {
				continue
			}
			return LiveStats{}, err
		}
		total.Idle += stats.Idle
		total.Working += stats.Working
		total.Waiting += stats.Waiting
		total.AsksOpen += stats.AsksOpen
	}
	return total, nil
}

// EventSubscriberCount reports the process-wide event dispatcher registration.
// Session subscriptions belong to each owner and are outside this count.
func (s *Service) EventSubscriberCount() int {
	if s.options.OnEvent != nil {
		return 1
	}
	return 0
}
