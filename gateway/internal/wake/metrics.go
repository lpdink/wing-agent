package wake

import "sync/atomic"

// DeliveryCounts are attempts grouped by outcome for one trigger kind.
type DeliveryCounts struct {
	Delivered uint64
	Failed    uint64
}

// Metrics contains the process-local wake counters for the gateway's scraper.
type Metrics struct {
	Session, Timer DeliveryCounts
	Held           uint64
	CyclesRejected uint64
	DispatchFailed uint64
	WriteLost      uint64
}

type deliveryCounters struct {
	delivered atomic.Uint64
	failed    atomic.Uint64
}

func (c *deliveryCounters) snapshot() DeliveryCounts {
	return DeliveryCounts{Delivered: c.delivered.Load(), Failed: c.failed.Load()}
}

type counters struct {
	session, timer deliveryCounters
	held           atomic.Uint64
	cyclesRejected atomic.Uint64
	dispatchFailed atomic.Uint64
	writeLost      atomic.Uint64
}

// Metrics returns counters that app exposes as wing_wake_deliveries_total,
// wing_wake_held_total, and component="wake" samples of wing_errors_total.
func (s *Service) Metrics() Metrics {
	return Metrics{
		Session: s.counters.session.snapshot(), Timer: s.counters.timer.snapshot(),
		Held: s.counters.held.Load(), CyclesRejected: s.counters.cyclesRejected.Load(), DispatchFailed: s.counters.dispatchFailed.Load(),
		WriteLost: s.counters.writeLost.Load(),
	}
}
