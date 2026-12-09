package app

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"os"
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
	return settings.Problem{Kind: settings.InvalidValue, Message: "配置合法但运行时装配失败：" + last.Name + ": " + *last.Detail}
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
	var sessionLock *os.File
	if err == nil {
		sessionLock, err = lockDirectory(a.sessionsPath, a.coreLock)
	}
	if err == nil {
		_, err = a.resetProviders(values)
	}
	if !result.add("runtime", "", err) {
		_ = closeDirectory(sessionLock)
		return result
	}
	previous := a.state.Load()
	// Startup work can resolve the candidate configuration while the setup
	// policy still guards the HTTP and WebSocket front doors.
	candidate := *previous
	candidate.config, candidate.commands = config, registry
	a.state.Store(&candidate)
	if a.services.Start != nil {
		err = a.services.Start(a.ctx, config)
	}
	if !result.add("background jobs", "", err) {
		a.state.Store(previous)
		_ = closeDirectory(sessionLock)
		return result
	}
	a.sessionLock = sessionLock
	var authDetail string
	if values.Gateway.Auth.Enabled && len(values.Gateway.Auth.Keys) == 0 {
		authDetail = "gateway.auth.enabled=true but keys list is empty — ALL requests (including /api/system/reload) will be rejected with 401. Edit config.yaml and restart to fix."
		a.logger.Warn(authDetail)
	}
	result.add("auth", authDetail, nil)
	a.publish(config, registry)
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
	values := config.Values()
	hookDetail, err := a.inspectHooks(values.Hooks)
	result.add("hooks", hookDetail, err)
	registry, err := a.loadCommands(values.Commands.Paths)
	result.add("prompt commands", "", err)
	count, err := a.resetProviders(values)
	result.add("provider", fmt.Sprintf("rebuilt %d provider(s)", count), err)
	// Publish the valid config even when one of the independent resource steps fails.
	a.publish(config, registry)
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

func (a *App) resetProviders(values settings.Values) (int, error) {
	configs := make([]provider.Config, 0, len(values.Providers))
	for _, value := range values.Providers {
		config := provider.DefaultConfig()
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
				return 0, fmt.Errorf("provider %q extra body: %w", value.Name, err)
			}
			config.ExtraBody = encoded
		}
		configs = append(configs, config)
	}
	return a.pool.Reset(configs)
}

func seconds(value float64) time.Duration { return time.Duration(value * float64(time.Second)) }
