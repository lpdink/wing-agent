package session

import (
	"reflect"
	"testing"
)

func TestEventFilterPreservesBatchAndBackpressure(t *testing.T) {
	var batches [][]string
	send := func(events ...Event) bool {
		var ids []string
		for _, e := range events {
			ids = append(ids, e.UUID)
		}
		batches = append(batches, ids)
		return false
	}
	first := Event{Type: "text", UUID: "a"}
	other := Event{Type: "reasoning", UUID: "b"}
	last := Event{Type: "text", UUID: "c"}
	filtered := kindFilter{"text": {}}.wrap(send)
	empty := kindFilter{}.wrap(send)
	if !filtered() || !filtered(other) || !filtered(other, other) || !empty(first) {
		t.Fatal("a skipped batch signaled backpressure")
	}
	if filtered(first) || filtered(first, other, last) || kindFilter(nil).wrap(send)(other) {
		t.Fatal("subscriber backpressure lost")
	}
	if !reflect.DeepEqual(batches, [][]string{{"a"}, {"a", "c"}, {"b"}}) {
		t.Fatalf("sent batches: %v", batches)
	}
}

func BenchmarkSingleEventFilter(b *testing.B) {
	send := kindFilter{"text": {}}.wrap(func(batch ...Event) bool { return len(batch) == 1 })
	for _, kind := range []string{"text", "reasoning"} {
		b.Run(kind, func(b *testing.B) {
			batch := []Event{{Type: kind, Data: "delta"}}
			for b.Loop() {
				if !send(batch...) {
					b.Fatal("unexpected backpressure")
				}
			}
		})
	}
}
