// Package provider adapts conversation messages to upstream model calls.
package provider

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
)

// Protocol selects the upstream API.
type Protocol string

const (
	OpenAI    Protocol = "openai"
	Anthropic Protocol = "anthropic"
)

// Config describes one upstream client. MaxRetries counts retries after the
// first attempt. A zero MaxRetryDelay allows immediate retries. Settings that
// specify a null connection limit map to DefaultHTTPConnections.
type Config struct {
	Name              string
	Protocol          Protocol
	BaseURL           string
	APIKey            string
	UserAgentPreset   string
	AnthropicVersion  string
	TimeoutFirstChunk time.Duration
	TimeoutTotal      time.Duration
	StreamIdleTimeout time.Duration
	MaxConnections    int
	MaxRetries        int
	MaxRetryDelay     time.Duration
	ExplicitCacheMode *bool
	ReasoningEffort   string
	MaxTokens         int64
	ExtraBody         json.RawMessage
	ImageDelivery     ImageDelivery
	ImageMaxBytes     *int64
	Logger            *slog.Logger
	// OnResponse observes each successful response before its body is read.
	// It runs synchronously with the request context and its streaming flag.
	OnResponse func(context.Context, Protocol, bool)

	// Timing defaults were supplied before applying the effective settings.
	timeoutsResolved bool
}

const DefaultHTTPConnections = 100

// DefaultConfig returns defaults for a newly declared provider.
func DefaultConfig() Config {
	return Config{
		Protocol: OpenAI, UserAgentPreset: "qwen-code", AnthropicVersion: "2023-06-01",
		TimeoutFirstChunk: 300 * time.Second, TimeoutTotal: 600 * time.Second,
		StreamIdleTimeout: 120 * time.Second, MaxConnections: 2000,
		MaxRetries: 10, MaxRetryDelay: 180 * time.Second, MaxTokens: 128000, timeoutsResolved: true,
	}
}

// WithResolvedLimits applies the limits in an effective settings snapshot.
// Settings supplies 2000 for an omitted connection limit and nil for an
// explicit null. Retry limits have already had any defaults applied.
func (c Config) WithResolvedLimits(connections *int, retries int, retryDelay time.Duration) Config {
	c.MaxConnections = DefaultHTTPConnections
	if connections != nil {
		c.MaxConnections = *connections
	}
	c.MaxRetries = retries
	c.MaxRetryDelay = retryDelay
	return c
}

// ToolDelta is a partial argument fragment for the live tool projection.
type ToolDelta struct {
	ID           string
	Name         string
	ArgsFragment string
	Final        bool
}

// PendingTool is the full argument fragment received so far for one tool.
type PendingTool struct {
	ID           string
	Name         string
	ArgsFragment string
}

// Frame carries live fragments, completed tool calls, usage, a retry notice,
// or the authoritative Blocks array. Attempt is one-based.
type Frame struct {
	Attempt       int
	Text          string
	Thinking      string
	ToolDeltas    []ToolDelta
	ToolCalls     []conversation.Block
	ToolAttempted bool
	Blocks        []conversation.Block
	Usage         *conversation.Usage
	CacheSegments []CacheSegment
	Retry         *Retry
	droppedTool   bool
}

// Result snapshots the most recent attempt, even when Generate is interrupted.
// Final indicates delivery of an authoritative array, which can be empty.
type Result struct {
	Attempt       int
	Blocks        []conversation.Block
	Final         bool
	Pending       []PendingTool
	Unfinished    int
	ToolAttempted bool
	Usage         *conversation.Usage
	StopReason    *string
	CacheSegments []CacheSegment
}

// Retry reports each failed transport attempt, including the exhausted one.
type Retry struct {
	Stage      string
	Attempt    int
	MaxRetries int
	Delay      time.Duration
	Exhausted  bool
	Err        error
}

type chatAPI uint8

const (
	compatibleChat chatAPI = iota
	openAIChat
	deepSeekChat
)

// Min executes model calls against one immutable upstream configuration.
type Min struct {
	config            Config
	addCacheControl   bool
	addPromptCacheKey bool
	chatAPI           chatAPI
	extra             map[string]json.RawMessage
	endpoint          string
	headers           http.Header
	client            *http.Client
	lifetime          context.Context
	close             context.CancelCauseFunc
}

// ConfigError carries a bounded diagnostic alongside the original client error.
type ConfigError struct {
	Name, Kind string
	error
}

func (e *ConfigError) Unwrap() error { return e.error }

func New(config Config) (*Min, error) {
	invalid := func(kind string, err error) (*Min, error) {
		return nil, &ConfigError{Name: config.Name, Kind: kind, error: err}
	}
	defaults := DefaultConfig()
	if config.Protocol == "" {
		config.Protocol = defaults.Protocol
	}
	if config.Protocol != OpenAI && config.Protocol != Anthropic {
		return invalid("invalid_protocol", fmt.Errorf("unknown provider protocol %q", config.Protocol))
	}
	if config.MaxConnections < 0 || config.MaxRetries < 0 || config.MaxRetryDelay < 0 {
		return invalid("invalid_limits", fmt.Errorf("provider connection and retry limits must be nonnegative"))
	}
	if config.MaxConnections == 0 {
		config.MaxConnections = defaults.MaxConnections
	}
	if config.Logger == nil {
		config.Logger = slog.Default()
	}
	if config.MaxTokens == 0 {
		config.MaxTokens = defaults.MaxTokens
	}
	if config.TimeoutFirstChunk == 0 && !config.timeoutsResolved {
		config.TimeoutFirstChunk = defaults.TimeoutFirstChunk
	}
	if config.TimeoutTotal == 0 && !config.timeoutsResolved {
		config.TimeoutTotal = defaults.TimeoutTotal
	}
	if config.StreamIdleTimeout == 0 {
		config.StreamIdleTimeout = defaults.StreamIdleTimeout
	}
	if config.AnthropicVersion == "" {
		config.AnthropicVersion = defaults.AnthropicVersion
	}
	if config.UserAgentPreset == "" {
		config.UserAgentPreset = defaults.UserAgentPreset
	}
	if config.ImageDelivery == "" {
		config.ImageDelivery = Followup
		if config.Protocol == Anthropic {
			config.ImageDelivery = Inline
		}
	}
	if config.ImageDelivery != Inline && config.ImageDelivery != Followup {
		return invalid("invalid_image_delivery", fmt.Errorf("unknown image delivery %q", config.ImageDelivery))
	}
	config.ImageMaxBytes = copyPointer(config.ImageMaxBytes)
	endpoint, err := modelEndpoint(config.BaseURL, config.Protocol)
	if err != nil {
		return invalid("invalid_base_url", err)
	}
	extra := make(map[string]json.RawMessage)
	if len(config.ExtraBody) > 0 {
		raw, err := wirejson.Object(config.ExtraBody)
		if err != nil {
			return invalid("invalid_extra_body", err)
		}
		if err := json.Unmarshal(raw, &extra); err != nil {
			return invalid("invalid_extra_body", fmt.Errorf("invalid provider extra body: %w", err))
		}
	}
	explicitCache := config.ExplicitCacheMode == nil || *config.ExplicitCacheMode
	addCacheControl, addPromptCacheKey := explicitCache, explicitCache
	api := compatibleChat
	config.ExtraBody = nil
	config.ExplicitCacheMode = nil
	headers := make(http.Header)
	headers.Set("Content-Type", "application/json")
	headers.Set("Accept", "*/*")
	if config.Protocol == Anthropic {
		headers.Set("x-api-key", config.APIKey)
		headers.Set("anthropic-version", config.AnthropicVersion)
		headers.Set("User-Agent", "wing-gateway")
	} else {
		if err := setUserAgent(headers, config.UserAgentPreset); err != nil {
			return invalid("invalid_user_agent", err)
		}
		headers.Set("Authorization", "Bearer "+config.APIKey)
		// The official Chat Completions APIs accept different cache and
		// reasoning fields. Leave explicit extra_body entries intact.
		switch strings.ToLower(endpoint.Hostname()) {
		case "api.openai.com":
			api = openAIChat
			_, hasKey := extra["prompt_cache_key"]
			addPromptCacheKey = explicitCache && !hasKey
			addCacheControl = false
		case "api.deepseek.com":
			api = deepSeekChat
			addCacheControl = false
			addPromptCacheKey = false
		default:
			for _, name := range []string{"enable_thinking", "preserve_thinking"} {
				if _, exists := extra[name]; !exists {
					extra[name] = json.RawMessage(`true`)
				}
			}
		}
	}
	proxy, err := proxyForClient()
	if err != nil {
		return invalid("proxy_configuration", err)
	}
	transport := &http.Transport{
		Proxy:                 proxy,
		DialContext:           (&net.Dialer{Timeout: 5 * time.Second, KeepAlive: 30 * time.Second}).DialContext,
		TLSHandshakeTimeout:   5 * time.Second,
		ResponseHeaderTimeout: fallbackTimeout,
		MaxConnsPerHost:       config.MaxConnections,
		MaxIdleConnsPerHost:   min(config.MaxConnections, 20),
		IdleConnTimeout:       5 * time.Second,
	}
	client := &http.Client{
		Transport: transport,
		CheckRedirect: func(_ *http.Request, _ []*http.Request) error {
			return http.ErrUseLastResponse
		},
	}
	lifetime, closeClient := context.WithCancelCause(context.Background())
	return &Min{
		config: config, extra: extra, endpoint: endpoint.String(), headers: headers,
		addCacheControl: addCacheControl, addPromptCacheKey: addPromptCacheKey, chatAPI: api,
		client: client, lifetime: lifetime, close: closeClient,
	}, nil
}

func modelEndpoint(base string, protocol Protocol) (*url.URL, error) {
	u, err := url.Parse(base)
	if err != nil || u.Host == "" || (u.Scheme != "http" && u.Scheme != "https") {
		return nil, fmt.Errorf("provider base URL must be an HTTP or HTTPS URL")
	}
	path := "/chat/completions"
	if protocol == Anthropic {
		path = "/v1/messages"
	}
	// Append to the escaped path so query parameters and encoded slashes survive.
	escaped := strings.TrimRight(u.EscapedPath(), "/") + path
	u.Path, _ = url.PathUnescape(escaped)
	u.RawPath = escaped
	return u, nil
}

// Close cancels active requests and releases idle upstream connections.
func (m *Min) Close() {
	m.close(ErrClosed)
	m.client.CloseIdleConnections()
}

// Generate emits frames synchronously and returns the final or partial result.
// A clean Anthropic EOF without message_stop returns Final=false and no
// transport error. The caller owns any retry based on generation validity.
func (m *Min) Generate(ctx context.Context, call Call, emit func(Frame)) (Result, error) {
	if emit == nil {
		emit = func(Frame) {}
	}
	if m.lifetime.Err() != nil {
		m.reportRetry(emit, 1, ErrClosed, 0, true)
		return Result{}, ErrClosed
	}
	ctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	stop := context.AfterFunc(m.lifetime, func() { cancel(ErrClosed) })
	defer stop()
	if m.lifetime.Err() != nil {
		cancel(ErrClosed)
	}
	acc := call.Accumulator
	if acc == nil {
		acc = new(Accumulator)
	}
	delay := min(3*time.Second, m.config.MaxRetryDelay)
	for attempt := 1; ; attempt++ {
		if err := context.Cause(ctx); err != nil {
			if attempt == 1 {
				acc.begin(0, m.config.Protocol, call.Model)
			}
			return acc.Snapshot(), err
		}
		acc.begin(attempt, m.config.Protocol, call.Model)
		prepared, err := m.BuildRequest(ctx, call)
		if err == nil {
			err = m.exchange(ctx, call.Stream, prepared, acc, emit)
		}
		result := acc.Snapshot()
		if result.Final || err == nil {
			return result, err
		}
		if cause := context.Cause(ctx); cause != nil {
			return result, cause
		}
		if !retryable(err) || attempt > m.config.MaxRetries {
			m.reportRetry(emit, attempt, err, 0, true)
			return result, err
		}
		m.reportRetry(emit, attempt, err, delay, false)
		timer := time.NewTimer(delay)
		select {
		case <-ctx.Done():
			timer.Stop()
			return result, context.Cause(ctx)
		case <-timer.C:
		}
		delay += min(delay, m.config.MaxRetryDelay-delay)
	}
}

func (m *Min) reportRetry(emit func(Frame), attempt int, err error, delay time.Duration, exhausted bool) {
	emit(Frame{Attempt: attempt, Retry: &Retry{Stage: "transport", Attempt: attempt, MaxRetries: m.config.MaxRetries, Delay: delay, Exhausted: exhausted, Err: err}})
}

// ErrClosed marks a call rejected or cancelled by the client lifecycle.
var ErrClosed = errors.New("provider client has been closed")

func copyPointer[T any](p *T) *T {
	if p == nil {
		return nil
	}
	v := *p
	return &v
}
