package app

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"net/http"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func TestCoverageCancellationDoesNotPublishUncommittedInput(t *testing.T) {
	for _, operation := range []string{"interrupt", "update"} {
		t.Run(operation, func(t *testing.T) {
			upstream, requests := coverageProvider(t, provider.OpenAI, false)
			entered, canceled, settle := make(chan struct{}), make(chan struct{}), make(chan struct{})
			services := coverageSessionServices(func(_ Dependencies, opts *session.Options) {
				run := opts.Run
				opts.Run = func(ctx context.Context, active *session.Turn) session.Result {
					if active.RequestID != "preparing" {
						return run(ctx, active)
					}
					close(entered)
					<-ctx.Done()
					close(canceled)
					select {
					case <-settle:
					case <-t.Context().Done():
					}
					return session.Result{Err: ctx.Err()}
				}
			})
			h := startCoverageGateway(t, upstream, provider.OpenAI, services)
			id := h.create(t, "cancel-coverage", coverageFields{})
			sender := h.socket(t, "cancel-sender")
			sender.send(t, coverageMessage(id, "preparing", "cancel before commit"))
			coverageReceive(t, entered)
			h.post(t, "send", coverageMessage(id, "queued", "cancel while queued"))
			listener := h.socket(t, "cancel-listener")
			state := h.subscribe(t, listener, id)
			pending := state["pending_user_messages"].([]any)
			if len(state["messages"].([]any)) != 0 || len(pending) != 2 ||
				pending[0].(map[string]any)["origin_request_id"] != "preparing" || pending[1].(map[string]any)["origin_request_id"] != "queued" {
				t.Fatalf("preparing snapshot: %+v", state)
			}
			input := coverageFields{"session_id": id}
			if operation == "update" {
				input["agent"] = "default"
			}
			req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, h.base+"/api/session/"+operation, bytes.NewReader(coverageJSON(t, input)))
			if err != nil {
				t.Fatal(err)
			}
			req.Header.Set("Content-Type", "application/json")
			reply := make(chan error, 1)
			go func() {
				res, err := h.client.Do(req)
				if err != nil {
					reply <- err
					return
				}
				defer res.Body.Close()
				body, err := io.ReadAll(res.Body)
				if err == nil && res.StatusCode != http.StatusOK {
					err = fmt.Errorf("%s failed: %d %s", operation, res.StatusCode, body)
				}
				reply <- err
			}()
			coverageReceive(t, canceled)
			if operation == "update" {
				h.json(t, http.MethodPost, "/api/session/send", coverageMessage(id, "during-replacement", "blocked"), "", http.StatusConflict)
			}
			close(settle)
			if err := coverageReceive(t, reply); err != nil {
				t.Fatal(err)
			}
			forbidden := []string{"user_message_committed", "turn_started", "user_message_queued", "error"}
			dropped := listener.expect(t, "user_messages_dropped", forbidden...)
			interrupted := listener.expect(t, "interrupted", forbidden...)
			if !reflect.DeepEqual(dropped["origin_request_ids"], []any{"preparing"}) || !reflect.DeepEqual(interrupted["dropped_request_ids"], []any{"preparing", "queued"}) || len(requests) != 0 {
				t.Fatalf("cancel receipts: %+v and %+v", dropped, interrupted)
			}
			fresh := h.socket(t, "cancel-reconnect")
			state = h.subscribe(t, fresh, id)
			if state["status"] != "idle" || len(state["messages"].([]any)) != 0 || len(state["pending_user_messages"].([]any)) != 0 {
				t.Fatalf("state after cancel: %+v", state)
			}
			fresh.send(t, coverageMessage(id, "retry", "recovered input"))
			queued := listener.expect(t, "user_message_queued", "user_message_committed", "turn_started", "error")
			if queued["origin_request_id"] != "retry" {
				t.Fatalf("canceled or rejected input produced queued frame: %+v", queued)
			}
			listener.expect(t, "done", "error")
			assertCoverageUserTexts(t, coverageReceive(t, requests), "recovered input")
		})
	}
}
