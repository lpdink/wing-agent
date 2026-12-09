package app

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/observability"
	"github.com/lpdink/wing-agent/gateway/internal/observability/logging"
	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type gatewayMetrics struct {
	app      *App
	registry *metrics.Registry
	ledger   *observability.Ledger
	store    *storage.FileStore
	sessions func(context.Context) (metrics.SessionReadout, error)
}

func (a *App) newMetrics(started time.Time, commit string, store *storage.FileStore) *gatewayMetrics {
	m := &gatewayMetrics{app: a, store: store}
	m.registry = metrics.New(metrics.Options{
		Version: a.version, Commit: commit, StartedAt: started,
		Home: filepath.Dir(filepath.Dir(a.path)), Logger: a.logger,
		Identity: m.metricIdentity,
	})
	m.ledger = observability.NewLedger(a.db, observability.LedgerOptions{
		Logger: a.logger, DatabaseFailure: func(kind string) { m.registry.RecordError("db", kind) },
	})
	if a.db == nil {
		m.registry.RecordError("db", "degraded")
	}
	return m
}

func (m *gatewayMetrics) register(router *httpapi.Router) {
	router.HandleFunc(http.MethodGet, "/metrics", m.scrape)
	router.HandleFunc(http.MethodGet, "/api/usage", m.usage)
}

func (m *gatewayMetrics) config() *settings.Config { return m.app.state.Load().config }

func (m *gatewayMetrics) metricIdentity(provider, model string) (string, string) {
	cfg := m.config()
	if cfg == nil {
		return "other", "other"
	}
	p, ok := cfg.LookupProvider(provider)
	if !ok {
		return "other", "other"
	}
	if _, ok := p.LookupModel(model); !ok {
		return provider, "other"
	}
	return provider, model
}

func (m *gatewayMetrics) scrape(w http.ResponseWriter, r *http.Request) {
	state := m.app.state.Load()
	if !state.policy.Setup && !state.config.Gateway().Metrics.Enabled {
		httpapi.WriteError(w, &httpapi.Error{Status: 404, Detail: "Not Found"})
		return
	}
	sources := metrics.Sources{SetupMode: state.policy.Setup, DBReady: m.app.db != nil}
	if wire := m.app.activeWire.Load(); wire != nil {
		sources.Backlog = func() (int64, int64, error) {
			stats := wire.WebSocketStats()
			return stats.BacklogBytes, stats.MaxBacklogBytes, nil
		}
	}
	if terminal := m.app.terminal; terminal != nil {
		sources.Terminals = func() (int, error) { return len(terminal.List()), nil }
	}
	if pool := m.app.pool; pool != nil {
		sources.Providers = func() (map[string]int, error) { return pool.Inflight(), nil }
	}
	if m.sessions != nil {
		sources.Sessions = func() (metrics.SessionReadout, error) { return m.sessions(r.Context()) }
	}
	w.Header().Set("Content-Type", metrics.ContentType)
	_, _ = io.WriteString(w, m.registry.Render(sources))
}

func (m *gatewayMetrics) usage(w http.ResponseWriter, r *http.Request) {
	query, err := parseUsageRequest(r.URL.Query())
	if err != nil {
		httpapi.WriteError(w, err)
		return
	}
	cfg := m.config()
	report, err := m.ledger.Report(r.Context(), query, func(provider, model string) *string {
		if cfg != nil {
			if p, ok := cfg.LookupProvider(provider); ok {
				if spec, ok := p.LookupModel(model); ok {
					return spec.DisplayName
				}
			}
		}
		return nil
	})
	switch {
	case errors.Is(err, observability.ErrUnknownSession):
		httpapi.WriteError(w, &httpapi.Error{Status: 404, Detail: err.Error()})
	case errors.Is(err, observability.ErrInvalidUsageQuery):
		httpapi.WriteError(w, &httpapi.Error{Status: 400, Detail: err.Error()})
	case err != nil:
		httpapi.WriteError(w, err)
	default:
		httpapi.WriteJSON(w, http.StatusOK, report)
	}
}

func parseUsageRequest(values url.Values) (observability.UsageQuery, error) {
	query := observability.UsageQuery{
		Since: usageParameter(values, "since"), Until: usageParameter(values, "until"),
		SessionID: usageParameter(values, "session_id"),
	}
	if group := usageParameter(values, "group_by"); group != nil {
		value := observability.GroupBy(*group)
		query.GroupBy = &value
	}
	if tree := usageParameter(values, "tree"); tree != nil {
		switch strings.ToLower(*tree) {
		case "1", "true", "t", "on", "yes", "y":
			query.Tree = true
		case "0", "false", "f", "off", "no", "n":
		default:
			return query, &httpapi.Error{Status: 422, Detail: "Invalid boolean query parameter: tree"}
		}
	}
	if limit := usageParameter(values, "limit"); limit != nil {
		n, err := strconv.Atoi(strings.TrimSpace(*limit))
		if err != nil || n < 1 || n > observability.MaxLimit {
			return query, &httpapi.Error{Status: 422, Detail: "limit must be an integer between 1 and " + strconv.Itoa(observability.MaxLimit)}
		}
		query.Limit = &n
	}
	return query, nil
}

func usageParameter(values url.Values, name string) *string {
	items := values[name]
	if len(items) == 0 {
		return nil
	}
	return &items[len(items)-1]
}

func (m *gatewayMetrics) observeRetry(_ context.Context, retry provider.Retry) {
	class := provider.ErrorClass(retry.Err)
	if retry.Stage == "generation" {
		class = "invalid_generation"
	}
	m.registry.RecordLLMFailure(retry.Stage, class, retry.Exhausted)
}

// onEvent is called for live session events before transport fanout. Writes use
// the application context so cancellation of the original input cannot erase
// already published facts. The ledger bounds contention with its busy budget.
func (m *gatewayMetrics) onEvent(event session.Event) {
	switch event.Type {
	case "llm_call_metrics", "llm_call_finished", "tool_call_result", "compact_done", "user_message_accepted", "turn_result", "ask_settled", "interrupted", "turn_started":
		m.recordSessionEvent(event)
	}
	m.registry.RecordEvent(event.Type, 0)
}

func (m *gatewayMetrics) recordSessionEvent(event session.Event) {
	ctx := logging.WithCorrelation(m.app.ctx, logging.Correlation{SessionID: event.SessionID, RequestID: event.RequestID})
	at, err := time.ParseInLocation("2006-01-02T15:04:05", event.CreatedAt, time.Local)
	if err != nil {
		at = time.Now()
	}
	attribution := observability.Attribution{At: at, SessionID: metricID(event.SessionID), RequestID: metricID(event.RequestID)}
	wire := event.Wire()
	switch event.Type {
	case "llm_call_metrics":
		m.recordLLM(ctx, attribution, wire)
	case "llm_call_finished":
		m.registry.RecordLLMFinished(metricValue[string](wire, "stop_reason"))
	case "tool_call_result":
		call := observability.ToolCall{Attribution: attribution, Name: metricValue[string](wire, "tool_name"),
			CallID: metricField[string](wire, "tool_call_id"), Success: metricValue[bool](wire, "tool_success"),
			DurationMS: metricField[int64](wire, "duration_ms")}
		m.ledger.RecordToolCall(ctx, call)
		m.registry.RecordTool(call.Name, call.Success, metricDuration(call.DurationMS))
	case "compact_done":
		m.ledger.RecordCompaction(ctx, observability.Compaction{At: at, SessionID: event.SessionID,
			Model: metricField[string](wire, "model"), OriginalTokens: metricField[int64](wire, "original_tokens"),
			CompressedTokens: metricField[int64](wire, "compressed_tokens")})
	case "user_message_accepted":
		m.ledger.RecordUserMessage(ctx, observability.UserMessage{At: at, SessionID: event.SessionID,
			OriginSessionID: metricField[string](wire, "origin_session_id")})
		m.registry.Add(metrics.UserMessages, 1)
	case "turn_result":
		m.registry.RecordTurn(metricValue[string](wire, "subtype"), metricValue[int](wire, "num_turns"),
			metricDuration(metricField[int64](wire, "duration_ms")))
	case "ask_settled":
		state := metricValue[string](wire, "state")
		switch state {
		case "answered", "timed_out", "cancelled":
			m.registry.Add(metrics.AsksSettled, 1, state)
		}
	case "interrupted":
		m.registry.Add(metrics.Interrupts, 1)
	case "turn_started":
		m.app.logger.LogAttrs(ctx, slog.LevelInfo, "Running turn", logging.TurnRunning.Attr())
	}
}

func (m *gatewayMetrics) recordLLM(ctx context.Context, attr observability.Attribution, wire conversation.RawRecord) {
	call := observability.LLMCall{Attribution: attr, Model: metricValue[string](wire, "model"),
		Provider: metricField[string](wire, "provider"), PromptTokens: metricValue[int64](wire, "prompt_tokens"),
		CompletionTokens: metricValue[int64](wire, "completion_tokens"), CachedTokens: metricValue[int64](wire, "cached_tokens"),
		FirstChunkRTMS: metricField[float64](wire, "first_chunk_rt_ms"), TokensPerSecond: metricField[float64](wire, "tokens_per_sec"),
		DurationMS: metricField[int64](wire, "duration_ms"), StopReason: metricField[string](wire, "stop_reason")}
	m.ledger.RecordLLMCall(ctx, call)
	usage := metrics.LLMUsage{Provider: metricValue[string](wire, "provider"), Model: call.Model,
		PromptTokens: call.PromptTokens, CompletionTokens: call.CompletionTokens, Cached: call.CachedTokens,
		CacheVerdict: metricValue[string](wire, "cache_verdict"), CacheExpected: metricField[int64](wire, "cache_expected_tokens")}
	if duration := metricDuration(call.DurationMS); duration != nil {
		usage.Duration = *duration
	}
	if call.FirstChunkRTMS != nil {
		usage.FirstChunk = time.Duration(*call.FirstChunkRTMS * float64(time.Millisecond))
	}
	m.registry.RecordLLMUsage(ctx, usage)
}

func metricField[T any](wire conversation.RawRecord, key string) *T {
	var value *T
	if raw := wire[key]; raw != nil && json.Unmarshal(raw, &value) == nil {
		return value
	}
	return nil
}

func metricValue[T any](wire conversation.RawRecord, key string) T {
	if value := metricField[T](wire, key); value != nil {
		return *value
	}
	var zero T
	return zero
}

func metricID(value string) *string {
	if value == "" {
		return nil
	}
	return &value
}

func metricDuration(ms *int64) *time.Duration {
	if ms == nil {
		return nil
	}
	duration := time.Duration(*ms) * time.Millisecond
	return &duration
}
