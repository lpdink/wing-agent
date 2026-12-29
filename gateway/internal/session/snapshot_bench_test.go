package session

import (
	"encoding/json"
	"fmt"
	"strconv"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func BenchmarkManagedSnapshot(b *testing.B) {
	const id = "benchmark-snapshot"
	const active = 100
	for _, ancestors := range []int{0, 10_000} {
		b.Run(fmt.Sprintf("ancestors_%d", ancestors), func(b *testing.B) {
			ctx := b.Context()
			// The active window has the same compact root and messages in both cases.
			records := make([]json.RawMessage, 0, ancestors+active)
			previous := ""
			appendMessages := func(prefix string, count int, startsWithUser bool) {
				for i := range count {
					uuid := prefix + strconv.Itoa(i)
					fields := `"role":"user","content":"benchmark message"`
					if (i%2 == 0) != startsWithUser {
						fields = `"role":"assistant","content_blocks":[{"type":"text","text":"benchmark reply"}]`
					}
					records = append(records, fmt.Appendf(nil, `{"uuid":%q,"parent_uuid":%q,%s}`, uuid, previous, fields))
					previous = uuid
				}
			}
			appendMessages("older-", ancestors, true)
			records = append(records, fmt.Appendf(nil, `{"uuid":"summary","role":"user","sender":"compaction","content":"[Compact] summary","usage_boundary_uuid":"summary","unzip_last_uuid":%q}`, previous))
			previous = "summary"
			appendMessages("active-", active-1, false)
			store := storage.NewMemory()
			log, err := store.OpenLog(id)
			if err != nil {
				b.Fatal(err)
			}
			if err := historyWriteError(log.AppendBatch(records)); err != nil {
				b.Fatal(err)
			}
			log.Seal()
			cfg, issues := settings.Validate(map[string]any{
				"providers": []any{map[string]any{"name": "bench", "base_url": "http://127.0.0.1:9", "api_key": "test", "models": []any{map[string]any{"name": "model"}}}},
				"agents":    []any{map[string]any{"name": "bench", "model": "model", "tools": []any{}}},
			})
			if cfg == nil {
				b.Fatalf("invalid benchmark configuration: %v", issues)
			}
			service := NewService(ctx, Options{File: store, Config: func() *settings.Config { return cfg }})
			defer func() {
				if err := service.Close(ctx); err != nil {
					b.Error(err)
				}
			}()
			snapshot, err := service.Resume(ctx, id, Override{})
			if err != nil || len(snapshot.Messages) != active || snapshot.Stats.MessageCount != active {
				b.Fatalf("active window has %d messages, stats=%+v, err=%v", len(snapshot.Messages), snapshot.Stats, err)
			}
			history, err := invoke(ctx, service.owner(id), func(st *state) ([]conversation.Node, error) {
				return st.chain.RetainedHistory(), nil
			})
			if err != nil || len(history) != ancestors+active {
				b.Fatalf("retained history has %d nodes, want %d, err=%v", len(history), ancestors+active, err)
			}
			for i, node := range history[:ancestors] {
				if node.Message == nil || node.Message.UUID != "older-"+strconv.Itoa(i) {
					b.Fatalf("missing or misplaced ancestor older-%d", i)
				}
			}
			var want []conversation.BranchTarget
			for i, message := range snapshot.Messages {
				uuid := "summary"
				if i > 0 {
					uuid = "active-" + strconv.Itoa(i-1)
				}
				retained := history[ancestors+i].Message
				if message.UUID != uuid || retained == nil || retained.UUID != uuid {
					b.Fatalf("expected %q at active position %d in snapshot and history", uuid, i)
				}
				if i%2 == 0 {
					want = append(want, conversation.BranchTarget{UUID: uuid, Content: message.Text(), Role: conversation.RoleUser})
				}
			}
			want = append(want, conversation.BranchTarget{UUID: "current", Content: "(current)", Role: conversation.RoleUser})
			targets, err := service.Branches(ctx, id)
			if err != nil || len(targets) != len(want) {
				b.Fatalf("got %d branch targets, want %d, err=%v", len(targets), len(want), err)
			}
			for i, target := range targets {
				if target != want[i] {
					b.Fatalf("branch target %d = %+v, want %+v", i, target, want[i])
				}
			}
			b.Run("get", func(b *testing.B) {
				for b.Loop() {
					if _, err := service.Get(ctx, id); err != nil {
						b.Fatal(err)
					}
				}
			})
			b.Run("branches", func(b *testing.B) {
				for b.Loop() {
					if _, err := service.Branches(ctx, id); err != nil {
						b.Fatal(err)
					}
				}
			})
			b.Run("rewind_current", func(b *testing.B) {
				for b.Loop() {
					if _, err := service.Rewind(ctx, id, "current"); err != nil {
						b.Fatal(err)
					}
				}
			})
			b.Run("subscribe_replay", func(b *testing.B) {
				send := func(...Event) bool { return true }
				for b.Loop() {
					if err := service.Subscribe(ctx, ctx, id, "benchmark", true, nil, send); err != nil {
						b.Fatal(err)
					}
				}
			})
		})
	}
}
