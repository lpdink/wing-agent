package app

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"sync"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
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

func (r *remoteTools) Register(_ context.Context, client *httpapi.Client, hostID string, specs []httpapi.RemoteToolSpec) ([]string, error) {
	converted := make([]tools.Spec, 0, len(specs))
	for _, spec := range specs {
		params := make([]tools.Param, 0, len(spec.Params))
		for _, param := range spec.Params {
			params = append(params, tools.Param(param))
		}
		converted = append(converted, tools.Spec{Name: spec.Name, LLMName: spec.LLMName, Description: spec.Description, Params: params, InputSchema: spec.InputSchema})
	}
	r.mu.Lock()
	host := r.hosts[client]
	r.mu.Unlock()
	if host == nil || client.Context().Err() != nil {
		return nil, fmt.Errorf("client '%s' has no active WebSocket connection", client.ID())
	}
	refs, err := r.remote.RegisterHost(host, hostID, converted)
	if errors.Is(err, tools.ErrHostSuperseded) {
		return nil, &httpapi.Error{Status: http.StatusConflict, Code: "tool_host_superseded", Detail: err.Error()}
	}
	return refs, err
}

func (r *remoteTools) Resolve(client *httpapi.Client, result httpapi.ToolCallResult) {
	r.mu.Lock()
	defer r.mu.Unlock()
	reply := tools.RemoteReply{Result: result.Result, IsError: result.IsError, Media: result.Media}
	if !r.remote.Resolve(r.hosts[client], result.CallID, reply) {
		r.log.Debug("ignored remote tool result", "client_id", client.ID(), "call_id", result.CallID)
	}
}

type remoteSender struct{ client *httpapi.Client }

func (s remoteSender) SendToolCall(ctx context.Context, request tools.RemoteRequest) error {
	return s.client.SendToolCall(ctx, httpapi.ToolCallRequest(request))
}

func (s remoteSender) CancelToolCall(callID string) { s.client.CancelToolCall(callID) }
