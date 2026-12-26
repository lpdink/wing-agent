package turn

import (
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestFrameEventsQuantizesMeasuredDuration(t *testing.T) {
	usage := &conversation.Usage{PromptTokens: 7, FirstChunkRTMS: 0.125}
	for _, tc := range []struct {
		name    string
		elapsed time.Duration
		wantMS  int64
	}{
		{"zero", 0, 0},
		{"one nanosecond", time.Nanosecond, 1},
		{"just below a millisecond", 999999 * time.Nanosecond, 1},
		{"one millisecond", time.Millisecond, 1},
		{"one point nine milliseconds", 1900 * time.Microsecond, 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			events := frameEvents(provider.Frame{Usage: usage}, "fixture", tc.elapsed, CacheAttribution{})
			if len(events) != 1 || events[0].Type != "llm_call_metrics" {
				t.Fatalf("expected a usage event, got %+v", events)
			}
			data := events[0].Data.(fields)
			if data["duration_ms"] != tc.wantMS || data["first_chunk_rt_ms"] != usage.FirstChunkRTMS {
				t.Fatalf("duration_ms = %v, want %d, first_chunk_rt_ms = %v, want %v",
					data["duration_ms"], tc.wantMS, data["first_chunk_rt_ms"], usage.FirstChunkRTMS)
			}
		})
	}
	for _, usage := range []*conversation.Usage{nil, {}} {
		events := frameEvents(provider.Frame{Usage: usage, Text: "streaming"}, "fixture", time.Nanosecond, CacheAttribution{})
		if len(events) != 1 || events[0].Type != "text" {
			t.Fatalf("elapsed without billable usage emitted a metrics event: %+v", events)
		}
	}
}
