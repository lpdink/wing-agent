package turn

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func BenchmarkProviderStream(b *testing.B) {
	for _, protocol := range []provider.Protocol{provider.OpenAI, provider.Anthropic} {
		for _, segments := range []int{10, 1000} {
			for _, frames := range []int{256, 4096} {
				b.Run(fmt.Sprintf("%s/segments=%d/frames=%d/complete", protocol, segments, frames), func(b *testing.B) {
					benchmarkProviderStream(b, protocol, segments, frames, false)
				})
				b.Run(fmt.Sprintf("%s/segments=%d/frames=%d/interrupt", protocol, segments, frames), func(b *testing.B) {
					benchmarkProviderStream(b, protocol, segments, frames, true)
				})
			}
		}
	}
}

func benchmarkProviderStream(b *testing.B, protocol provider.Protocol, segments, frames int, interrupt bool) {
	chunk := "xy"
	header := ""
	delta := `data: {"choices":[{"delta":{"content":"xy"}}]}` + "\n\n"
	terminal := `data: {"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}` + "\n\ndata: [DONE]\n\n"
	if protocol == provider.Anthropic {
		header = `data: {"type":"message_start","message":{"usage":{"input_tokens":10}}}` + "\n\n" +
			`data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}` + "\n\n"
		delta = `data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"xy"}}` + "\n\n"
		terminal = `data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}` + "\n\n" +
			`data: {"type":"message_stop"}` + "\n\n"
	}
	emitted := frames
	if interrupt {
		emitted /= 2
		terminal = ""
	}
	wire := header + strings.Repeat(delta, emitted) + terminal
	wantText := strings.Repeat(chunk, emitted)
	upstreamDone := make(chan struct{}, 1)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		defer func() { upstreamDone <- struct{}{} }()
		w.Header().Set("Content-Type", "text/event-stream")
		_, _ = io.WriteString(w, wire)
		if interrupt {
			w.(http.Flusher).Flush()
			<-req.Context().Done()
		}
	}))
	defer upstream.Close()
	client, err := provider.New(provider.Config{Protocol: protocol, BaseURL: upstream.URL})
	if err != nil {
		b.Fatal(err)
	}
	defer client.Close()
	binding := Binding{Provider: "fixture", Model: "fixture", System: conversation.SystemPrompt{Base: "system"}, GenerationRetry: &RetryPolicy{}}
	// The system wire and new input account for the other two segments.
	history := make([]conversation.Message, segments-2)
	historyText := "history segment"
	var parent string
	for i := range history {
		id := fmt.Sprintf("history-%04d", i)
		history[i] = conversation.Message{UUID: id, ParentUUID: parent, Role: conversation.RoleUser, Content: &historyText}
		parent = id
	}
	segmentCount := make(chan int, 1)
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) { return binding, nil },
		Generate: func(ctx context.Context, _ string, call provider.Call, emit func(provider.Frame)) (provider.Result, error) {
			result, err := client.Generate(ctx, call, emit)
			segmentCount <- len(result.CacheSegments)
			return result, err
		},
	})
	var interruptTime time.Duration
	b.ReportAllocs()
	for b.Loop() {
		interruptTime += benchmarkStreamTurn(b, runner, history, emitted, wantText, interrupt, segmentCount, upstreamDone)
	}
	if interrupt {
		b.ReportMetric(float64(interruptTime.Nanoseconds())/float64(b.N), "ns/interrupt")
	}
}

func benchmarkStreamTurn(b *testing.B, runner *Runner, history []conversation.Message, frames int, wantText string, interrupt bool, segmentCount <-chan int, upstreamDone <-chan struct{}) time.Duration {
	b.Helper()
	ctx, cancel := context.WithTimeout(b.Context(), 10*time.Second)
	defer cancel()
	s := session.New(ctx, "stream", testJournal(nil), history, runner.Run)
	defer func() {
		if err := s.Close(ctx); err != nil {
			b.Error(err)
		}
	}()
	ready := make(chan struct{})
	var received int
	if err := s.Attach(ctx, "bench", false, func(session.Snapshot) bool { return true }, func(events ...session.Event) bool {
		for _, event := range events {
			switch event.Type {
			case "text":
				received++
				if interrupt && received == frames {
					close(ready)
				}
			case "done":
				if !interrupt {
					close(ready)
				}
			}
		}
		return true
	}); err != nil {
		b.Fatal(err)
	}
	if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "begin"}); err != nil {
		b.Fatal(err)
	}
	select {
	case <-ready:
	case <-ctx.Done():
		b.Fatal(ctx.Err())
	}
	var latency time.Duration
	if interrupt {
		start := time.Now()
		if err := s.Interrupt(ctx); err != nil {
			b.Fatal(err)
		}
		latency = time.Since(start)
	}
	state, err := s.Snapshot(ctx)
	if err != nil || state.Status != "idle" || len(state.Messages) != len(history)+2 || received != frames {
		b.Fatalf("owner settlement: status=%s history=%d frames=%d err=%v", state.Status, len(state.Messages), received, err)
	}
	assistant := state.Messages[len(state.Messages)-1]
	if assistant.Text() != wantText || interrupt && (assistant.StopReason == nil || *assistant.StopReason != "interrupted") {
		b.Fatalf("unexpected assistant result: %+v", assistant)
	}
	if got := <-segmentCount; got != len(history)+2 {
		b.Fatalf("cache segments = %d, want %d", got, len(history)+2)
	}
	select {
	case <-upstreamDone:
	case <-ctx.Done():
		b.Fatal(ctx.Err())
	}
	return latency
}
