package app

import (
	"context"
	"fmt"
	"log/slog"
	"sync"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

// Tool hosts belong to a connection incarnation. The registry checks the
// exact attachment on both registration and result delivery.
type remoteTools struct {
	remote *tools.Remote
	log    *slog.Logger
	mu     sync.Mutex
	hosts  map[*httpapi.Client]*tools.Host
}

func (r *remoteTools) Attach(client *httpapi.Client) {
	r.mu.Lock()
	defer r.mu.Unlock()
	host, err := r.remote.Attach(client.ID(), remoteSender{client})
	if err != nil {
		r.log.Error("attach remote tool host", "client_id", client.ID(), "error", err)
		return
	}
	r.hosts[client] = host
	r.log.Info("attached tool host", "client_id", client.ID(), "receives_events", client.ReceivesEvents())
}

func (r *remoteTools) Detach(client *httpapi.Client) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.remote.Drop(r.hosts[client], "connection closed")
	delete(r.hosts, client)
}

func (r *remoteTools) Register(_ context.Context, client *httpapi.Client, specs []httpapi.RemoteToolSpec) ([]string, error) {
	converted := make([]tools.Spec, 0, len(specs))
	for _, spec := range specs {
		params := make([]tools.Param, 0, len(spec.Params))
		for _, param := range spec.Params {
			params = append(params, tools.Param(param))
		}
		converted = append(converted, tools.Spec{Name: spec.Name, LLMName: spec.LLMName, Description: spec.Description, Params: params})
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.hosts[client] == nil || client.Context().Err() != nil {
		return nil, fmt.Errorf("client '%s' has no active WebSocket connection", client.ID())
	}
	return r.remote.RegisterBatch(r.hosts[client], converted)
}

func (r *remoteTools) Resolve(client *httpapi.Client, result httpapi.ToolCallResult) {
	r.mu.Lock()
	defer r.mu.Unlock()
	reply := tools.RemoteReply{Result: result.Result, IsError: result.IsError, Media: result.Media}
	if !r.remote.Resolve(r.hosts[client], result.CallID, reply) {
		r.log.Debug("ignored remote tool result", "client_id", client.ID(), "call_id", result.CallID)
	}
}

func (r *remoteTools) scope(message httpapi.Message, input *session.Input) error {
	client := message.Client
	if client == nil || !client.ReceivesEvents() {
		return fmt.Errorf("scoped_tools requires a user WebSocket")
	}
	r.mu.Lock()
	host := r.hosts[client]
	r.mu.Unlock()
	specs := make([]tools.Declaration, len(message.ScopedTools))
	for i, spec := range message.ScopedTools {
		specs[i] = tools.Declaration{Name: spec.Name, Description: spec.Description, Parameters: spec.InputSchema}
	}
	bindings, err := r.remote.ScopedTools(host, message.RequestID, specs, client.CancelToolCall)
	if err != nil {
		return err
	}
	return input.SetScopedTools(client.Context(), message.SessionID, bindings)
}

type remoteSender struct{ client *httpapi.Client }

func (s remoteSender) SendToolCall(ctx context.Context, request tools.RemoteRequest) error {
	return s.client.SendToolCall(ctx, httpapi.ToolCallRequest(request))
}
