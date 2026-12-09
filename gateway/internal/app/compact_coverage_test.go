package app

import (
	"context"
	"encoding/json"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestCoverageOldWebSocketKeepsQueuedInputAcrossCompactionRefresh(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	const id = "compact-refresh"
	entered, release := make(chan struct{}), make(chan struct{})
	var store *storage.FileStore
	services := coverageSessionServices(func(deps Dependencies, opts *session.Options) {
		store = deps.Storage
		run := opts.Run
		opts.Run = func(ctx context.Context, active *session.Turn) session.Result {
			switch active.RequestID {
			case "seed":
				if err := active.CommitInput(ctx); err != nil {
					return session.Result{Err: err}
				}
				block := conversation.Block{Type: conversation.BlockText, Text: "seed answer with enough details to start a background compaction"}
				if err := active.Commit(ctx, []conversation.Message{{Role: conversation.RoleAssistant, Blocks: []conversation.Block{block}}}); err != nil {
					return session.Result{Err: err}
				}
				if err := active.PrepareContext(ctx); err != nil {
					return session.Result{Err: err}
				}
				// Model the successful main response headers that authorize the summary.
				return session.Result{Err: active.StartPreparedCompaction(ctx)}
			case "delta":
				close(entered)
				select {
				case <-release:
				case <-ctx.Done():
					return session.Result{Err: ctx.Err()}
				}
			}
			return run(ctx, active)
		}
		opts.Summarize = func(context.Context, session.CompactRequest) (session.Summary, error) {
			return session.Summary{Text: "<summary>retained seed facts</summary>"}, nil
		}
	})
	h := startCoverageGatewayWithWindow(t, upstream, provider.OpenAI, services, 96, 64)
	h.create(t, id, coverageFields{})
	old, sender := h.socket(t, "old-compact-subscriber"), h.socket(t, "compact-sender")
	h.subscribe(t, old, id)
	sender.send(t, coverageMessage(id, "seed", "a seed message containing enough context to trigger a background summary"))
	old.expect(t, "done", "error", "sync_session")
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	deadline := time.Now().Add(5 * time.Second)
	for {
		payload, err := log.ReadAux(conversation.PendingCompactKey)
		if err != nil {
			t.Fatal(err)
		}
		if len(payload) > 0 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("background compaction did not save its pending result")
		}
		time.Sleep(time.Millisecond)
	}
	text := strings.Repeat("new material to cross the compaction threshold; ", 8)
	sender.send(t, coverageMessage(id, "delta", text))
	coverageReceive(t, entered)
	old.send(t, coverageMessage(id, "queued", "still queued"))
	queued := old.expectWhere(t, "user_message_queued", func(frame coverageFields) bool { return frame["origin_request_id"] == "queued" }, "sync_session", "error")
	if queued["session_id"] != id || queued["content"] != "still queued" {
		t.Fatalf("old connection queued receipt: %+v", queued)
	}
	close(release)
	refresh := old.expect(t, "session_history_refreshed", "sync_session", "error")
	var pending []json.RawMessage
	if err := json.Unmarshal(coverageJSON(t, refresh["pending_user_messages"]), &pending); err != nil || len(pending) != 1 {
		t.Fatalf("refresh pending input: %v, %v", refresh["pending_user_messages"], err)
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(pending[0], &fields); err != nil || string(fields["origin_request_id"]) != `"queued"` ||
		string(fields["content"]) != `"still queued"` || string(fields["media"]) != `[]` || string(fields["origin_session_id"]) != `null` {
		t.Fatalf("queued input wire shape in refresh: %s, %v", pending[0], err)
	}
	messages := refresh["messages"].([]any)
	if len(messages) != 2 || !strings.Contains(messages[0].(map[string]any)["content"].(string), "retained seed facts") || messages[1].(map[string]any)["content"] != text {
		t.Fatalf("refresh did not show the compacted chain and delta: %+v", messages)
	}
	old.expect(t, "done", "sync_session", "error")
	accepted := old.expect(t, "user_message_accepted", "sync_session", "error")
	if !reflect.DeepEqual(accepted["origin_request_id"], "queued") {
		t.Fatalf("queued input lost after refresh: %+v", accepted)
	}
	old.expect(t, "done", "sync_session", "error")
	coverageReceive(t, requests)
	coverageReceive(t, requests)
	// The rejection is the last frame on this subscriber's ordered queue. It
	// closes the observation window after both done events.
	old.send(t, coverageMessage(id, "queued", "duplicate"))
	old.expect(t, "error", "sync_session")
}
