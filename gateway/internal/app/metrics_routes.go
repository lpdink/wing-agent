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
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
	"github.com/lpdink/wing-agent/gateway/internal/wake"
)

type gatewayMetrics struct {
	app              *App
	registry         *metrics.Registry
	ledger           *observability.Ledger
	store            *storage.FileStore
	sessions         func(context.Context) (metrics.SessionReadout, error)
	webSockets       func() metrics.WebSocketReadout
	remoteToolHosts  func() int
	eventSubscribers func() int
	wakeMetrics      func() wake.Metrics

	stopHeartbeat context.CancelFunc
	heartbeatDone <-chan struct{}
}

func (a *App) newMetrics(started time.Time, commit string, store *storage.FileStore) *gatewayMetrics {
	m := &gatewayMetrics{app: a, store: store}
	m.registry = metrics.New(metrics.Options{
		Version: a.version, Commit: commit, StartedAt: started,
		Home: filepath.Dir(filepath.Dir(a.path)), Logger: a.logger,
		Identity: m.metricIdentity,
	})
	m.ledger = observability.NewLedger(a.db, observability.LedgerOptions{
		Logger: a.logger, AsyncAudit: true,
		DatabaseFailure: func(kind string) { m.registry.RecordError("db", kind) },
	})
	if a.db == nil {
		m.registry.RecordError("db", "degraded")
	}
	if store != nil {
		store.ObserveAppend(func(elapsed time.Duration, bytes int64) {
			m.registry.Observe(metrics.StoreAppend, elapsed.Seconds())
			m.registry.Add(metrics.StoreWrittenBytes, bytes)
		})
		store.ObserveErrors(func(kind string) { m.registry.RecordError("store", kind) })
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
	knownProvider, knownModel := cfg.MatchModel(provider, model)
	if !knownProvider {
		return "other", "other"
	}
	if !knownModel {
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
	if m.webSockets != nil {
		sources.WebSockets = func() (metrics.WebSocketReadout, error) { return m.webSockets(), nil }
	}
	if m.wakeMetrics != nil {
		sources.Wake = func() metrics.WakeReadout {
			wake := m.wakeMetrics()
			return metrics.WakeReadout{Session: metrics.WakeDeliveryReadout(wake.Session), Timer: metrics.WakeDeliveryReadout(wake.Timer),
				Held: wake.Held, CyclesRejected: wake.CyclesRejected, DispatchFailed: wake.DispatchFailed, WriteLost: wake.WriteLost}
		}
	}
	if m.remoteToolHosts != nil {
		sources.RemoteToolHosts = func() (int, error) { return m.remoteToolHosts(), nil }
	}
	if m.eventSubscribers != nil {
		sources.Subscribers = func() (int, error) { return m.eventSubscribers(), nil }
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
	query, err := parseUsageRequest(httpapi.ParseQuery(r.URL.RawQuery))
	if err != nil {
		httpapi.WriteError(w, err)
		return
	}
	cfg := m.config()
	report, err := m.ledger.Report(r.Context(), query, func(provider, model string) *string {
		if cfg != nil {
			if p, ok := cfg.LookupProvider(provider); ok {
				if spec, ok := p.LookupModel(model); ok && spec.DisplayName != nil && strings.TrimSpace(*spec.DisplayName) != "" {
					return spec.DisplayName
				}
			}
		}
		return nil
	})
	switch {
	case errors.Is(err, observability.ErrAuditUnavailable):
		httpapi.WriteError(w, &httpapi.Error{Status: http.StatusServiceUnavailable, Detail: err.Error()})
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
	var problems []string
	if tree := usageParameter(values, "tree"); tree != nil {
		switch strings.ToLower(*tree) {
		case "1", "true", "t", "on", "yes", "y":
			query.Tree = true
		case "0", "false", "f", "off", "no", "n":
		default:
			problems = append(problems, "Input should be a valid boolean, unable to interpret input")
		}
	}
	if limit := usageParameter(values, "limit"); limit != nil {
		n, problem := httpapi.QueryInt(*limit, 1, observability.MaxLimit)
		if problem == "" {
			query.Limit = &n
		} else {
			problems = append(problems, problem)
		}
	}
	if len(problems) > 0 {
		return query, &httpapi.Error{Status: 422, Detail: strings.Join(problems, "; ")}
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

func (m *gatewayMetrics) attachWebSockets(read func() (httpapi.WebSocketStats, int), remote *remoteTools) {
	m.webSockets = func() metrics.WebSocketReadout {
		stats, clients := read()
		return metrics.WebSocketReadout{Clients: int64(clients), BacklogBytes: stats.BacklogBytes, MaxBacklogBytes: stats.MaxBacklogBytes,
			OutboundBytes: stats.OutboundBytes, OutboundFrames: stats.OutboundFrames, EventsChunked: stats.EventsChunked,
			RecycledBacklog: stats.RecycledBacklog, RecycledTimeout: stats.RecycledWriteTimeout, RecycledFailed: stats.RecycledSendFailed}
	}
	m.remoteToolHosts = func() int {
		remote.mu.Lock()
		defer remote.mu.Unlock()
		return len(remote.hosts)
	}
}

func (m *gatewayMetrics) onWebSocketDelivery(elapsed time.Duration) {
	m.registry.Observe(metrics.WSDelivery, elapsed.Seconds())
}

func (m *gatewayMetrics) onMediaUpload(bytes int64) {
	m.registry.Add(metrics.MediaUploads, 1)
	m.registry.Add(metrics.MediaUploadBytes, bytes)
}

func (m *gatewayMetrics) onWebSocketError(kind string) { m.registry.RecordError("ws", kind) }

func (m *gatewayMetrics) observeHTTP(method, path, route string, status int, elapsed time.Duration) {
	m.registry.RecordHTTP(method, path, route, status, elapsed)
}

func (m *gatewayMetrics) observeAuthRejection(reason string) {
	switch reason {
	case "missing_key", "invalid_key", "role_forbidden", "setup_non_loopback", "setup_non_loopback_bind":
		m.registry.Add(metrics.AuthRejections, 1, reason)
	}
}

func (m *gatewayMetrics) observeEventFanout(_ string, elapsed time.Duration) {
	m.registry.Observe(metrics.EventBusFanout, elapsed.Seconds())
}

// observeBackgroundJob records completed runs, including an empty sweep.
// Cancellation while the application stops does not represent a job outcome.
func (m *gatewayMetrics) observeBackgroundJob(ctx context.Context, job string, started time.Time, err error) {
	if ctx.Err() != nil {
		return
	}
	finished := time.Now()
	m.registry.Set(metrics.BackgroundDuration, finished.Sub(started).Seconds(), job)
	if err != nil {
		m.registry.Add(metrics.BackgroundFailures, 1, job)
		return
	}
	m.registry.Set(metrics.BackgroundSuccess, float64(finished.UnixMicro())/1e6, job)
}

func metricsCorrelation(ctx context.Context, sessionID, requestID string) context.Context {
	return logging.WithCorrelation(ctx, logging.Correlation{SessionID: sessionID, RequestID: requestID})
}

func (m *gatewayMetrics) runTurn(run session.RunTurn) session.RunTurn {
	return func(ctx context.Context, active *session.Turn) session.Result {
		return run(metricsCorrelation(ctx, active.SessionID(), active.RequestID), active)
	}
}

type syncProviderResponse struct{ openAI bool }

// onProviderResponse runs when the provider accepts the response headers.
func (m *gatewayMetrics) onProviderResponse(ctx context.Context, protocol provider.Protocol, stream bool) {
	if protocol != provider.OpenAI {
		return
	}
	if stream {
		m.app.logger.LogAttrs(ctx, slog.LevelInfo, "[DONE] openai_compat response header received", logging.OpenAIResponseHeaders.Attr())
	} else if response, ok := ctx.Value(syncProviderResponse{}).(*syncProviderResponse); ok {
		response.openAI = true
	}
}

func (m *gatewayMetrics) summarize(ctx context.Context, runner *turn.Runner, request session.CompactRequest, binding turn.Binding) (session.Summary, error) {
	ctx = metricsCorrelation(ctx, request.SessionID, request.RequestID)
	response := &syncProviderResponse{}
	ctx = context.WithValue(ctx, syncProviderResponse{}, response)
	m.registry.Add(metrics.CompactionStarted, 1, request.Mode)
	started := time.Now()
	reply, err := runner.Summarize(ctx, turn.CompactRequest{SessionID: request.SessionID,
		Binding: binding, Work: request.Work, Instruction: request.Instruction})
	m.registry.Observe(metrics.CompactionDuration, time.Since(started).Seconds(), request.Mode)
	if reply.Generation != "" {
		m.registry.Add(metrics.CompactionGeneration, 1, request.Mode, reply.Generation)
	}
	if reply.OutputFormat != "" {
		m.registry.Add(metrics.CompactionOutput, 1, request.Mode, reply.OutputFormat)
	}
	if err == nil && response.openAI {
		m.app.logger.LogAttrs(ctx, slog.LevelInfo, "[DONE] openai_compat sync call", logging.OpenAISyncComplete.Attr())
	}
	summary := session.Summary{Text: reply.Text, DurationMS: reply.Duration.Milliseconds()}
	if reply.Usage != nil {
		summary.Usage = *reply.Usage
		m.registry.RecordCompactionTokens(ctx, request.Mode, summary.Usage.PromptTokenCount(), summary.Usage.CompletionTokenCount())
	}
	return summary, err
}

func (m *gatewayMetrics) onEvict(id, reason string) {
	m.registry.Add(metrics.SessionsEvicted, 1, reason)
	ctx := metricsCorrelation(m.app.ctx, id, "")
	m.app.logger.LogAttrs(ctx, slog.LevelInfo, "Session evicted: "+id+" ("+reason+")", logging.SessionEvicted.Attr())
}

// The runtime still supplies this hook. Summarize records the provider usage.
// observeTerminalReaped is called by the terminal service's reap callback.
func (m *gatewayMetrics) observeTerminalReaped(reason string) {
	if reason == "idle" || reason == "exited" {
		m.registry.Add(metrics.TerminalsReaped, 1, reason)
	}
}

func (m *gatewayMetrics) onCreate(id string, meta storage.Metadata) {
	m.ledger.RecordSessionCreated(metricsCorrelation(m.app.ctx, id, ""), catalogSession(id, meta))
}

func failureClass(stage string, err error) string {
	if stage == "generation" {
		return "invalid_generation"
	}
	return provider.ErrorClass(err)
}

func (m *gatewayMetrics) observeRetry(_ context.Context, retry provider.Retry) {
	m.registry.RecordLLMFailure(retry.Stage, failureClass(retry.Stage, retry.Err), retry.Exhausted)
}

func (m *gatewayMetrics) logModelFailure(ctx context.Context, failure turn.ModelFailure) {
	level, message := slog.LevelError, "Model call failed"
	if failure.Retrying {
		level, message = slog.LevelWarn, "Model call retry"
	}
	// A resumed model can come from arbitrary history. Only use bounded catalog identities.
	name, model := m.metricIdentity(failure.Provider, failure.Model)
	class := failureClass(failure.Stage, failure.Err)
	if failure.Operation == "compact" && failure.Stage == "operation" {
		class = "compact_timeout"
	}
	attrs := []slog.Attr{
		slog.String("operation", failure.Operation), slog.String("provider", logIdentity(name)), slog.String("model", logIdentity(model)),
		slog.String("stage", failure.Stage), slog.String("class", class), slog.Int("attempt", failure.Attempt),
	}
	var upstream *provider.HTTPError
	if errors.As(failure.Err, &upstream) {
		attrs = append(attrs, slog.Int("status", upstream.StatusCode))
	}
	m.app.logger.LogAttrs(ctx, level, message, attrs...)
}

func logIdentity(value string) string {
	if len(value) > 128 || strings.Contains(value, "://") {
		return "other"
	}
	return value
}

// onEvent submits live audit facts before transport fanout. The audit writer
// settles accepted facts even after the original request is canceled.
func (m *gatewayMetrics) onEvent(event session.Event) {
	switch event.Type {
	case "llm_call_metrics", "llm_call_finished", "tool_call_result", "compact_done", "user_message_accepted", "turn_result", "ask_settled", "interrupted", "turn_started":
		m.recordSessionEvent(event)
	}
	m.registry.CountEvent(event.Type)
}

func (m *gatewayMetrics) recordSessionEvent(event session.Event) {
	ctx := metricsCorrelation(m.app.ctx, event.SessionID, event.RequestID)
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
			OriginSessionID: metricField[string](wire, "origin_session_id"), SenderKind: metricField[string](wire, "sender")})
		m.registry.Add(metrics.UserMessages, 1)
	case "turn_result":
		m.registry.RecordTurn(metricValue[string](wire, "subtype"), metricValue[int](wire, "num_turns"),
			metricDuration(metricField[int64](wire, "duration_ms")))
	case "ask_settled":
		if answer, ok := event.Data.(session.Answer); ok && answer.Input != nil && answer.Input.ToolCallID != "" {
			input := answer.Input
			m.ledger.RecordUserMessage(ctx, observability.UserMessage{At: at, SessionID: event.SessionID,
				OriginSessionID: metricID(input.OriginSessionID), SenderKind: metricID(string(input.Sender)), ToolCallID: &input.ToolCallID})
		}
		state := metricValue[string](wire, "state")
		switch state {
		case "answered", "expired", "cancelled", "interrupted":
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

// startHeartbeat attaches the scrape clock to the application's lifetime,
// including setup mode. Call it once before serving requests.
func (m *gatewayMetrics) startHeartbeat() {
	ctx, cancel := context.WithCancel(m.app.ctx)
	done := make(chan struct{})
	m.stopHeartbeat, m.heartbeatDone = cancel, done
	go func() {
		defer close(done)
		m.registry.RunHeartbeat(ctx)
	}()
}

func (m *gatewayMetrics) close(ctx context.Context) error {
	if m.stopHeartbeat != nil {
		m.stopHeartbeat()
	}
	err := m.ledger.CloseAudit(ctx)
	if m.heartbeatDone != nil {
		select {
		case <-m.heartbeatDone:
		case <-ctx.Done():
			return errors.Join(err, ctx.Err())
		}
	}
	return err
}

// backfillCatalog is a supervised startup job in operational mode, after the
// application acquires the session directory lock.
func (m *gatewayMetrics) backfillCatalog(ctx context.Context) {
	started := time.Now()
	var err error
	if m.store != nil && m.app.db != nil {
		_, err = m.ledger.BackfillCatalog(ctx, func(yield func(observability.CatalogCandidate, error) bool) {
			m.catalogCandidates(ctx, yield)
		})
	}
	m.observeBackgroundJob(ctx, "session-catalog", started, err)
	if err != nil && ctx.Err() == nil {
		m.app.logger.WarnContext(ctx, "Could not backfill the session catalog", "error", err)
	}
}

func (m *gatewayMetrics) catalogCandidates(ctx context.Context, yield func(observability.CatalogCandidate, error) bool) {
	if ctx.Err() != nil {
		return
	}
	live, err := m.store.CatalogSummaries(ctx)
	if err != nil && !yield(observability.CatalogCandidate{}, err) {
		return
	}
	for _, row := range live {
		candidate := catalogCandidate(row.ID, row.Metadata)
		candidate.FirstRecord = func(ctx context.Context) (json.RawMessage, error) {
			if err := ctx.Err(); err != nil {
				return nil, err
			}
			log, err := m.store.OpenLog(row.ID)
			if err != nil {
				return nil, err
			}
			var first json.RawMessage
			err = log.Scan(func(record json.RawMessage) bool {
				first = record
				return false
			})
			return first, err
		}
		if !yield(candidate, nil) {
			return
		}
	}
	if ctx.Err() != nil {
		return
	}
	archived, err := m.store.ListArchived()
	if err != nil {
		yield(observability.CatalogCandidate{}, err)
		return
	}
	for _, row := range archived {
		if ctx.Err() != nil {
			return
		}
		fallback := catalogCandidate(row.ID, storage.Metadata{Workspace: row.Workspace,
			TemplateName: row.TemplateName, ModelID: row.ModelID, LastInteraction: row.LastInteraction})
		candidate := fallback
		candidate.LoadDetails = func(ctx context.Context) (observability.CatalogSession, string, error) {
			if err := ctx.Err(); err != nil {
				return observability.CatalogSession{}, "", err
			}
			meta, err := m.store.LoadCanonicalArchivedMetadata(row.ID)
			if err != nil || meta == nil {
				return fallback.CatalogSession, fallback.LastInteraction, err
			}
			details := catalogCandidate(row.ID, *meta)
			return details.CatalogSession, details.LastInteraction, nil
		}
		if !yield(candidate, nil) {
			return
		}
	}
}

func catalogCandidate(id string, meta storage.Metadata) observability.CatalogCandidate {
	candidate := observability.CatalogCandidate{CatalogSession: catalogSession(id, meta)}
	if meta.LastInteraction != nil {
		candidate.LastInteraction = *meta.LastInteraction
	}
	return candidate
}

func catalogSession(id string, meta storage.Metadata) observability.CatalogSession {
	result := observability.CatalogSession{SessionID: id, ParentSessionID: meta.ParentSessionID,
		ForkedFrom: meta.ForkedFrom, Workspace: meta.Workspace, TemplateName: meta.TemplateName, ModelID: meta.ModelID}
	if initial := meta.Creation; initial != nil {
		result.CreatedAt, result.Workspace, result.TemplateName, result.ModelID =
			initial.CreatedAt, initial.Workspace, initial.TemplateName, initial.ModelID
	}
	return result
}

// rebuildUsageRollup and reclaimDatabase use the caller's supervised job context.
func (m *gatewayMetrics) rebuildUsageRollup(ctx context.Context) {
	started := time.Now()
	err := m.ledger.EnsureUsageRollup(ctx, false)
	m.observeBackgroundJob(ctx, "usage-rollup", started, err)
}

func (m *gatewayMetrics) reclaimDatabase(ctx context.Context) {
	started := time.Now()
	result, err := m.app.db.ReclaimFreePages(ctx)
	m.observeBackgroundJob(ctx, "db-reclaim", started, err)
	if ctx.Err() != nil {
		return
	}
	if err != nil {
		kind := "reclaim_failed"
		if errors.Is(err, sqlite.ErrCheckpointBusy) || sqlite.IsBusy(err) {
			kind = "busy"
		}
		m.registry.RecordError("db", kind)
		m.app.logger.WarnContext(ctx, "wing.db reclaim", "error", err)
	}
	if result != nil {
		attrs := []slog.Attr{slog.Int64("bytes_before", result.BytesBefore), slog.Int64("bytes_after", result.BytesAfter),
			slog.Int64("freelist_before", result.FreePagesBefore)}
		if result.FreePagesAfter != nil {
			attrs = append(attrs, slog.Int64("freelist_after", *result.FreePagesAfter))
		}
		m.app.logger.LogAttrs(ctx, slog.LevelInfo, "wing.db reclaimed", attrs...)
	}
}
