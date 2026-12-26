package session

import (
	"context"
	"runtime"
	"strconv"
	"testing"
	"time"
)

func BenchmarkServiceClose(b *testing.B) {
	for _, count := range []int{1, 100, 1000} {
		b.Run(strconv.Itoa(count), func(b *testing.B) {
			var elapsed time.Duration
			var peak, waiters int
			for b.Loop() {
				b.StopTimer()
				ctx := b.Context()
				service := NewService(ctx, Options{})
				release := make(chan struct{})
				// Hold each owner in an accepted operation until all stops are observable.
				for i := range count {
					id := strconv.Itoa(i)
					owner := New(ctx, id, nil, nil, nil)
					service.loaded[id] = owner
					owner.operations <- func(*state) { <-release }
				}
				deadline, cancel := context.WithTimeout(ctx, 5*time.Second)
				closed := make(chan error, 1)
				before := runtime.NumGoroutine()
				b.StartTimer()
				start := time.Now()
				go func() { closed <- service.Close(deadline) }()
				for _, owner := range service.loaded {
					select {
					case <-owner.root.Done():
					case <-deadline.Done():
						close(release)
						cancel()
						b.Fatal(<-closed)
					}
				}
				elapsed += time.Since(start)
				live := runtime.NumGoroutine()
				peak = max(peak, live)
				waiters += live - before - 1 // Exclude the Close caller.
				close(release)
				err := <-closed
				cancel()
				if err != nil {
					b.Fatal(err)
				}
			}
			b.ReportMetric(float64(elapsed)/float64(b.N), "ns/cancel-all")
			b.ReportMetric(float64(peak), "peak-goroutines")
			b.ReportMetric(float64(waiters)/float64(b.N), "waiters/op")
		})
	}
}
