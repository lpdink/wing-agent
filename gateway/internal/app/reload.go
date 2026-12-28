package app

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net/url"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/commands"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
)

type reloadResult struct {
	OK      bool         `json:"ok"`
	Results []reloadItem `json:"results"`
}

type reloadItem struct {
	Name   string  `json:"name"`
	OK     bool    `json:"ok"`
	Detail *string `json:"detail"`
}

func (r *reloadResult) add(name, detail string, err error) bool {
	item := reloadItem{Name: name, OK: err == nil}
	if err != nil {
		r.OK = false
		detail = err.Error()
	}
	if detail != "" {
		item.Detail = &detail
	}
	r.Results = append(r.Results, item)
	return item.OK
}

func setupFailure(result reloadResult) settings.Problem {
	last := result.Results[len(result.Results)-1]
	detail := "failed"
	if last.Detail != nil {
		detail = *last.Detail
	}
	hint := "检查运行环境（日志目录写权限 / hooks / store 路径）后重启；配置文件本身没有内容问题"
	return settings.Problem{Kind: settings.InvalidValue, Message: "配置合法但运行时装配失败：" + last.Name + ": " + detail, Hint: &hint}
}

func (a *App) enterOperational(config *settings.Config) reloadResult {
	result := reloadResult{OK: true}
	result.add("config.yaml", "", nil)
	values := config.Values()
	result.add("log level", "", a.setLogLevel(values.Log.Level))
	if !result.OK {
		return result
	}
	registry, err := a.loadCommands(values.Commands.Paths)
	if !result.add("prompt commands", "", err) {
		return result
	}
	_, err = a.inspectHooks(values.Hooks)
	if err == nil {
		err = a.storeErr
	}
	if err == nil {
		err = a.coreLock.prepareSessions(a.sessionsPath)
	}
	var failures map[string]error
	if err == nil {
		failures, err = a.startProviders(values)
	}
	if !result.add("runtime", "", err) {
		return result
	}
	previous := a.state.Load()
	// Startup work can resolve the candidate configuration while the setup
	// policy still guards the HTTP and WebSocket front doors.
	next := a.configuredState(config, registry, failures)
	candidate := *next
	candidate.policy, candidate.problems = previous.policy, previous.problems
	a.state.Store(&candidate)
	if a.services.Start != nil {
		err = a.services.Start(a.ctx, config)
	}
	if !result.add("background jobs", "", err) {
		a.state.Store(previous)
		return result
	}
	var authDetail string
	if values.Gateway.Auth.Enabled && len(values.Gateway.Auth.Keys) == 0 {
		authDetail = "gateway.auth.enabled=true but keys list is empty — ALL requests (including /api/system/reload) will be rejected with 401. Edit config.yaml and restart to fix."
		a.logger.Warn(authDetail)
	}
	result.add("auth", authDetail, nil)
	a.state.Store(next)
	a.fleet.Reconcile(fleetConfig(config.Fleet()))
	return result
}

func (a *App) reload(ctx context.Context, config *settings.Config) reloadResult {
	result := reloadResult{OK: true}
	if config == nil {
		boot := settings.Boot(a.path)
		if !boot.OK() {
			result.add("config.yaml", "", fmt.Errorf("%s", boot.Detail))
			return result
		}
		config = boot.Config
	}
	result.add("config.yaml", "", nil)
	a.fleet.Reconcile(fleetConfig(config.Fleet()))
	values := config.Values()
	hookDetail, err := a.inspectHooks(values.Hooks)
	result.add("hooks", hookDetail, err)
	registry, err := a.loadCommands(values.Commands.Paths)
	result.add("prompt commands", "", err)
	count, err := a.resetProviders(values)
	result.add("provider", fmt.Sprintf("rebuilt %d provider(s)", count), err)
	var failures map[string]error
	if err != nil {
		a.logProviderFailure("provider reload failed", "reload", err)
		failures = a.state.Load().providerFailures
	}
	// Publish the valid config even when one of the independent resource steps fails.
	a.state.Store(a.configuredState(config, registry, failures))
	if wire := a.activeWire.Load(); wire != nil {
		wire.ResetSessionList()
	}
	err = nil
	if a.services.ReloadResources != nil {
		err = a.services.ReloadResources(ctx, config)
	}
	result.add("skills & rules", "", err)
	result.add("log level", "", a.setLogLevel(values.Log.Level))
	return result
}

func (a *App) inspectHooks(patterns []string) (string, error) {
	diagnostics, err := settings.InspectHooks(a.cwd, patterns)
	messages := diagnostics.Messages()
	for _, message := range messages {
		a.logger.Warn(message)
	}
	return strings.Join(messages, "\n"), err
}

func (a *App) loadCommands(paths []string) (*commands.Registry, error) {
	registry, warnings, err := commands.Load(a.cwd, paths)
	for _, warning := range warnings {
		a.logger.Warn("prompt command", "path", warning.Path, "detail", warning.Message)
	}
	return registry, err
}

func (a *App) setLogLevel(value string) error {
	var level slog.Level
	switch value {
	case "TRACE":
		level = slog.LevelDebug - 4
	case "SUCCESS":
		level = slog.LevelInfo + 1
	case "CRITICAL":
		level = slog.LevelError + 4
	case "WARNING":
		level = slog.LevelWarn
	default:
		if err := level.UnmarshalText([]byte(value)); err != nil {
			return err
		}
	}
	if a.logSink != nil {
		a.logSink.SetConsoleLevel(level)
	}
	return nil
}

func (a *App) logProviderFailure(message, operation string, err error) {
	name, kind := "other", "provider_configuration"
	if failure, ok := errors.AsType[*provider.ConfigError](err); ok {
		name, kind = logIdentity(failure.Name), failure.Kind
	}
	a.logger.Warn(message, "provider", name, "operation", operation, "kind", kind)
}

func (a *App) resetProviders(values settings.Values) (int, error) {
	configs, err := a.providerConfigs(values)
	if err != nil {
		return 0, err
	}
	return a.pool.Reset(configs)
}

// Startup can serve configuration and session operations when one upstream
// client cannot be constructed. Subsequent reload still replaces the entire
// provider pool only after all proposed clients can be constructed.
func (a *App) startProviders(values settings.Values) (map[string]error, error) {
	configs, err := a.providerConfigs(values)
	if err != nil {
		return nil, err
	}
	if _, err := a.pool.Initialize(configs); err == nil {
		return nil, nil
	}
	available := make([]provider.Config, 0, len(configs))
	failures := make(map[string]error)
	for _, config := range configs {
		client, err := provider.New(config)
		if err != nil {
			if _, parseErr := url.Parse(config.BaseURL); parseErr != nil {
				err = fmt.Errorf("InvalidURL: %w", err)
			}
			failures[config.Name] = err
			a.logProviderFailure("provider unavailable", "startup", err)
			continue
		}
		client.Close()
		available = append(available, config)
	}
	_, err = a.pool.Initialize(available)
	return failures, err
}

func (a *App) generate(ctx context.Context, name string, call provider.Call, emit func(provider.Frame)) (provider.Result, error) {
	if err := a.state.Load().providerFailures[name]; err != nil {
		return provider.Result{}, err
	}
	return a.pool.Generate(ctx, name, call, emit)
}

func (a *App) providerConfigs(values settings.Values) ([]provider.Config, error) {
	configs := make([]provider.Config, 0, len(values.Providers))
	for _, value := range values.Providers {
		config := provider.DefaultConfig()
		config.OnResponse = a.metrics.onProviderResponse
		config.Logger = a.logger
		config.Name = value.Name
		config.Protocol = provider.Protocol(value.Protocol)
		config.BaseURL = value.BaseURL
		config.APIKey = value.APIKey
		config.UserAgentPreset = values.UserAgent.Preset
		config.AnthropicVersion = value.AnthropicVersion
		config.TimeoutFirstChunk = seconds(value.TimeoutFirstChunk)
		config.TimeoutTotal = seconds(value.TimeoutTotal)
		config.MaxRetries = value.MaxRetries
		config.MaxRetryDelay = seconds(value.MaxRetryDelay)
		config.MaxTokens = int64(value.MaxTokens)
		config.ExplicitCacheMode = &value.ExplicitCacheMode
		config.MaxConnections = provider.DefaultHTTPConnections
		if value.MaxConnections != nil {
			config.MaxConnections = *value.MaxConnections
		}
		if value.ReasoningEffort != nil {
			config.ReasoningEffort = *value.ReasoningEffort
		}
		if value.ImageDelivery != nil {
			config.ImageDelivery = provider.ImageDelivery(*value.ImageDelivery)
		}
		if value.ImageMaxBytes != nil {
			limit := int64(*value.ImageMaxBytes)
			config.ImageMaxBytes = &limit
		}
		if len(value.ExtraBody) != 0 {
			encoded, err := json.Marshal(value.ExtraBody)
			if err != nil {
				return nil, fmt.Errorf("provider %q extra body: %w", value.Name, err)
			}
			config.ExtraBody = encoded
		}
		configs = append(configs, config)
	}
	return configs, nil
}

func seconds(value float64) time.Duration { return time.Duration(value * float64(time.Second)) }
