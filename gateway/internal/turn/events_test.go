package turn

import (
	"context"
	"encoding/json"
	"fmt"
	"reflect"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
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
			events := FrameEvents(provider.Frame{Usage: usage}, "fixture", tc.elapsed, CacheAttribution{})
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
		events := FrameEvents(provider.Frame{Usage: usage, Text: "streaming"}, "fixture", time.Nanosecond, CacheAttribution{})
		if len(events) != 1 || events[0].Type != "text" {
			t.Fatalf("elapsed without billable usage emitted a metrics event: %+v", events)
		}
	}
}

func TestFrameEventContentAndOrder(t *testing.T) {
	frame := provider.Frame{
		Thinking: "思考\n<&>", Text: "\"answer\"\u2028✓",
		ToolDeltas: []provider.ToolDelta{{ID: "id", ArgsFragment: "{"}},
		Usage:      &conversation.Usage{PromptTokens: 1},
	}
	events := FrameEvents(frame, "fixture", 0, CacheAttribution{})
	want := []string{"reasoning", "text", "tool_call_stream", "llm_call_metrics"}
	if len(events) != len(want) {
		t.Fatalf("events: %+v", events)
	}
	for i, kind := range want {
		if events[i].Type != kind {
			t.Fatalf("event %d = %s, want %s", i, events[i].Type, kind)
		}
	}
	for i, content := range []string{frame.Thinking, frame.Text} {
		e := events[i]
		e.SessionID, e.RequestID, e.CreatedAt, e.UUID = "session", "request", "stamp", "uuid"
		got := e.Wire()
		e.Data = fields{"content": content}
		if want := e.Wire(); !reflect.DeepEqual(got, want) {
			t.Fatalf("%s wire = %s, want %s", e.Type, got, want)
		}
	}
}

// Keep the managed owner and its subscriptions alive across iterations. The
// audit observer reads tool results, while each matching subscriber reads every event.
func benchmarkEventTurn(b *testing.B, subscribers int, kinds []string) *session.Turn {
	b.Helper()
	ctx := b.Context()
	started := make(chan *session.Turn, 1)
	svc := session.NewService(ctx, session.Options{
		File: storage.NewMemory(), Config: func() *settings.Config { return &settings.Config{} },
		Run: func(ctx context.Context, active *session.Turn) session.Result {
			started <- active
			<-ctx.Done()
			return session.Result{Err: ctx.Err()}
		},
		OnEvent: func(e session.Event) {
			if e.Type == "tool_call_result" && len(e.Wire()["tool_call_id"]) == 0 {
				b.Error("missing tool call ID")
			}
		},
	})
	b.Cleanup(func() {
		if err := svc.Close(context.Background()); err != nil {
			b.Error(err)
		}
	})
	snap, err := svc.Create(ctx, session.CreateOptions{})
	if err != nil {
		b.Fatal(err)
	}
	if err := svc.Post(ctx, snap.ID, session.Input{RequestID: "request", Content: "run"}); err != nil {
		b.Fatal(err)
	}
	active := <-started
	send := func(events ...session.Event) bool {
		for _, e := range events {
			if len(e.Wire()["type"]) == 0 {
				b.Error("missing event type")
			}
		}
		return true
	}
	for i := range subscribers {
		if err := svc.Subscribe(ctx, ctx, snap.ID, strconv.Itoa(i), false, kinds, send); err != nil {
			b.Fatal(err)
		}
	}
	return active
}

func BenchmarkFrameEventFanout(b *testing.B) {
	frames := [2]provider.Frame{{Text: "next token"}, {Thinking: "next thought"}}
	for _, n := range []int{0, 1, 8, 32} {
		for _, filter := range []struct {
			name  string
			kinds []string
		}{
			{"all", nil}, {"text", []string{"text"}}, {"empty", []string{}},
		} {
			if n == 0 && filter.kinds != nil {
				continue
			}
			b.Run(fmt.Sprintf("%s/subs=%d", filter.name, n), func(b *testing.B) {
				active := benchmarkEventTurn(b, n, filter.kinds)
				ctx := b.Context()
				i := 0
				for b.Loop() {
					events := FrameEvents(frames[i%2], "fixture", 0, CacheAttribution{})
					if err := active.PublishStream(ctx, nil, nil, events...); err != nil {
						b.Fatal(err)
					}
					i++
				}
			})
		}
	}
}

func BenchmarkToolResultFanout(b *testing.B) {
	for _, kib := range []int{1, 1024} {
		data := fields{
			"tool_call_id": "call", "tool_name": "Read", "tool_args": json.RawMessage(`{"path":"sample"}`),
			"tool_result": strings.Repeat("x", kib*1024), "tool_success": true, "model": "fixture",
			"tool_media": []conversation.ReplayMediaRef{}, "duration_ms": int64(1),
		}
		for _, n := range []int{0, 1, 4} {
			b.Run(fmt.Sprintf("%dKiB/subs=%d", kib, n), func(b *testing.B) {
				active := benchmarkEventTurn(b, n, []string{"tool_call_result"})
				ctx := b.Context()
				for b.Loop() {
					if err := active.Emit(ctx, "tool_call_result", data); err != nil {
						b.Fatal(err)
					}
				}
			})
		}
	}
}
