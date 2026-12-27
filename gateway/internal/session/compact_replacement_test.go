package session

import (
	"context"
	"errors"
	"slices"
	"testing"
)

func TestTemplateSwitchDuringManualCompact(t *testing.T) {
	for _, tc := range []struct {
		name   string
		queued []string
	}{
		{"empty", nil},
		{"queued", []string{"first", "second"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := testContext(t)
			started := make(chan struct{})
			service, _, root := fileService(t, ctx, Options{
				Summarize: func(ctx context.Context, _ CompactRequest) (Summary, error) {
					close(started)
					<-ctx.Done()
					return Summary{}, ctx.Err()
				},
			})
			const id = "compact-switch"
			seedHistory(t, root, id, `{}`, `{"uuid":"u1","role":"user","content":"original"}`)
			events := serviceWatcher(t, ctx, service, id, "observer")
			result := make(chan error, 1)
			go func() {
				_, err := service.Compact(ctx, id, "")
				result <- err
			}()
			waitForBarrier(t, ctx, started, "manual compaction did not start")
			for _, requestID := range tc.queued {
				if err := service.Post(ctx, id, Input{RequestID: requestID, Content: requestID}); err != nil {
					t.Fatal(err)
				}
				nextEvent(t, ctx, events, "delivered")
				nextEvent(t, ctx, events, "user_message_queued")
			}

			snap, err := service.Update(ctx, id, UpdateOptions{Agent: ptr("probe-agent")})
			if err != nil {
				t.Fatal(err)
			}
			if err := coverageReceive(t, ctx, result); !errors.Is(err, ErrBusy) {
				t.Fatalf("compact after template switch: %v", err)
			}
			if len(tc.queued) != 0 {
				receipt := nextEvent(t, ctx, events, "interrupted")
				if !slices.Equal(receipt.Data.([]string), tc.queued) {
					t.Fatalf("dropped %v, want %v", receipt.Data, tc.queued)
				}
			}
			nextEvent(t, ctx, events, "session_state_changed")
			if len(snap.Pending) != 0 || len(snap.Messages) != 1 || snap.Messages[0].UUID != "u1" {
				t.Fatalf("after switch: pending=%v messages=%v", snap.Pending, snap.Messages)
			}
		})
	}
}
