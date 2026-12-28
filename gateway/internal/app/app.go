// Package app owns the gateway's configuration and process-scoped services.
package app

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/commands"
	"github.com/lpdink/wing-agent/gateway/internal/fleet"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/observability/logging"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/settings/resourcepath"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/terminal"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

// Dependencies are shared by the application's process-scoped services. Config
// is nil before the first successful assembly. Published snapshots are immutable.
type Dependencies struct {
	Config         func() *settings.Config
	Commands       func() *commands.Registry
	BashRules      func() tools.BashRules
	Generate       func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error)
	RetryLimits    func(string) (int, time.Duration, bool)
	Tools          *tools.Registry
	Storage        *storage.FileStore
	SessionsPath   string
	CorePath       string
	WorkingDir     string
	DB             *sqlite.DB
	Logger         *slog.Logger
	Metrics        *gatewayMetrics
	SessionChanged func(string)
	ArchiveChanged func()
}

// Services supplies session transport and application-owned lifecycle callbacks.
// Start runs after settings are validated and before the app admits traffic.
// It must clean up any partial initialization on error so setup can retry.
type Services struct {
	Sessions         httpapi.Sessions
	SessionWorkspace httpapi.SessionWorkspace
	SessionFiles     httpapi.SessionFiles
	SessionList      httpapi.SessionListSource
	Register         func(*httpapi.Router)
	Start            func(context.Context, *settings.Config) error
	ReloadResources  func(context.Context, *settings.Config) error
	// Drain uses the graceful deadline to cancel unfinished work and joins
	// its settlement before Close releases session resources.
	Drain func(context.Context) error
	Close func(context.Context) error
}

type Options struct {
	WingHome, SessionsPath string
	Host                   *string
	Port                   *int
	Version, Commit        string
	LogOutput              io.Writer
	Shutdown               func()
	AdjustFDLimit          bool
	Services               func(context.Context, Dependencies) Services
}

type App struct {
	Endpoint         settings.Endpoint
	ctx              context.Context
	version          string
	docs             *settings.Store
	path             string
	cwd              string
	storeErr         error
	sessionsPath     string
	coreLock         *instanceLocks
	logger           *slog.Logger
	logSink          *logging.Sink
	pool             *provider.Pool
	tools            *tools.Registry
	db               *sqlite.DB
	metrics          *gatewayMetrics
	services         Services
	wire             *httpapi.Server
	activeWire       atomic.Pointer[httpapi.Server]
	fleet            *fleet.Supervisor
	terminal         *terminal.Service
	terminalReapDone chan struct{}
	server           *http.Server
	cancelHTTP       context.CancelFunc

	changes  sync.Mutex
	requests requestDrain
	state    atomic.Pointer[state]

	shutdownOnce sync.Once
	shutdownDone chan struct{}
	shutdownErr  error
}

type state struct {
	config           *settings.Config
	commands         *commands.Registry
	bashRules        tools.BashRules
	policy           httpapi.Policy
	problems         []settings.Problem
	providerFailures map[string]error
}

func New(ctx context.Context, options Options) (*App, error) {
	started := time.Now()
	path, err := settings.ConfigPath(options.WingHome)
	if err != nil {
		return nil, err
	}
	cwd, err := os.Getwd()
	if err != nil {
		return nil, err
	}
	core := filepath.Dir(path)
	sessionsPath := options.SessionsPath
	if sessionsPath == "" {
		sessionsPath = filepath.Join(core, "sessions")
	}
	sessionsPath, err = resourcepath.ExpandUser(sessionsPath)
	if err != nil {
		return nil, err
	}
	if !filepath.IsAbs(sessionsPath) {
		sessionsPath = cwd + string(os.PathSeparator) + sessionsPath
	}
	coreLock, err := lockInstance(core, sessionsPath)
	if err != nil {
		return nil, err
	}
	ready := false
	defer func() {
		if !ready {
			_ = coreLock.close()
		}
	}()
	boot := settings.Boot(path)
	endpoint := settings.DefaultEndpoint()
	if boot.Endpoint != nil {
		endpoint = *boot.Endpoint
	}
	if boot.OK() {
		gateway := boot.Config.Gateway()
		endpoint = settings.Endpoint{Host: gateway.Host, Port: gateway.Port}
	}
	if options.Host != nil {
		endpoint.Host = *options.Host
	}
	if options.Port != nil {
		endpoint.Port = *options.Port
	}

	if options.Version == "" {
		options.Version = "dev"
	}
	holder := lockHolder{PID: os.Getpid(), Host: endpoint.Host, Port: endpoint.Port, Version: options.Version, StartedAt: started.UTC()}
	if options.Commit != "" {
		holder.Commit = &options.Commit
	}
	if err := coreLock.identify(holder); err != nil {
		return nil, err
	}
	if options.LogOutput == nil {
		options.LogOutput = os.Stderr
	}
	logSink, logErr := logging.New(filepath.Join(core, "logs"), options.LogOutput, slog.LevelWarn, nil)
	logger := slog.New(slog.NewTextHandler(options.LogOutput, nil))
	if logErr != nil {
		logger.Error("initialize gateway log", "error", logErr)
	} else {
		logger = logSink.Logger()
	}
	defer func() {
		if !ready && logSink != nil {
			_ = logSink.Close()
		}
	}()
	var fdStatus nofileStatus
	if options.AdjustFDLimit {
		fdStatus = adjustNoFile()
	}
	store, storeErr := storage.NewFile(sessionsPath)

	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		return nil, fmt.Errorf("install built-in tools: %w", err)
	}
	pool, err := provider.NewPool(nil)
	if err != nil {
		return nil, err
	}
	dbPath := filepath.Join(core, "wing.db")
	db, err := sqlite.Open(ctx, dbPath)
	if err != nil {
		logger.Error("wing.db disabled at "+dbPath+":", "error", err)
	}
	a := &App{Endpoint: endpoint, ctx: ctx, path: path, version: options.Version, cwd: cwd,
		docs: settings.NewStore(path), logger: logger, logSink: logSink, storeErr: errors.Join(storeErr, logErr),
		pool: pool, tools: registry, db: db, sessionsPath: sessionsPath, coreLock: coreLock, shutdownDone: make(chan struct{})}
	a.setSetup(boot.Problems)
	requestContext, cancelHTTP := context.WithCancel(context.Background())
	a.cancelHTTP = cancelHTTP
	a.fleet = fleet.New(requestContext, logger)
	a.metrics = a.newMetrics(started, options.Commit, store)
	createServices := options.Services
	if createServices == nil {
		createServices = newServices
	}
	a.services = createServices(ctx, Dependencies{
		Config:      func() *settings.Config { return a.state.Load().config },
		Commands:    func() *commands.Registry { return a.state.Load().commands },
		BashRules:   func() tools.BashRules { return a.state.Load().bashRules },
		RetryLimits: a.pool.RetryLimits,
		Generate:    a.generate, Tools: registry, Storage: store, SessionsPath: sessionsPath, CorePath: core,
		WorkingDir: cwd, DB: db, Logger: logger, Metrics: a.metrics,
		SessionChanged: func(id string) {
			if wire := a.activeWire.Load(); wire != nil {
				wire.SessionChanged(id)
			}
		},
		ArchiveChanged: func() {
			if wire := a.activeWire.Load(); wire != nil {
				wire.ArchiveChanged()
			}
		},
	})
	if transport, ok := a.services.Sessions.(*sessionTransport); ok {
		transport.providerOptions = a.pool.Peek
	}
	if boot.OK() {
		result := a.enterOperational(boot.Config)
		if !result.OK {
			boot.Reason = settings.InvalidConfig
			a.setSetup([]settings.Problem{setupFailure(result)})
		}
	}
	if options.AdjustFDLimit {
		fdStatus.log(logger)
	}
	snapshot := a.state.Load()
	var origins []string
	if snapshot.config == nil {
		logger.Warn("gateway started in setup mode", "reason", boot.Reason, "config", path, "detail", snapshot.policy.SetupDetail)
	} else {
		origins = snapshot.config.Gateway().CORS.Origins
	}
	policyHost := endpoint.Host
	if policyHost == "" {
		policyHost = "0.0.0.0"
	}
	a.terminal = terminal.New(func(id, reason string) {
		a.metrics.observeTerminalReaped(reason)
		logger.Info("terminal reaped", "id", id, "reason", reason)
	})
	remote := tools.NewRemote(registry, func() time.Duration {
		if cfg := a.state.Load().config; cfg != nil {
			return seconds(cfg.Gateway().RemoteToolTimeout)
		}
		return tools.DefaultRemoteTimeout
	})
	remoteAdapter := &remoteTools{remote: remote, log: logger, hosts: make(map[*httpapi.Client]*tools.Host)}
	a.wire = httpapi.New(httpapi.Options{
		Host: policyHost, Version: options.Version, Commit: options.Commit, Started: started,
		Origins: origins, Logger: logger, Policy: func() httpapi.Policy { return a.state.Load().policy },
		Shutdown: options.Shutdown, Sessions: a.services.Sessions, HTTPMiddleware: a.serializeSettings,
		RemoteTools: remoteAdapter, OnWebSocketError: a.metrics.onWebSocketError,
		OnWebSocketDelivery: a.metrics.onWebSocketDelivery, OnMediaUpload: a.metrics.onMediaUpload,
		OnHTTPRequest: a.metrics.observeHTTP, OnAuthRejection: a.metrics.observeAuthRejection,
		Fleet: a.fleet, Terminals: a.terminal, SessionWorkspace: a.services.SessionWorkspace,
		SessionFiles: a.services.SessionFiles, SessionList: a.services.SessionList,
		Register: func(router *httpapi.Router) {
			a.register(router)
			a.metrics.register(router)
			if a.services.Register != nil {
				a.services.Register(router)
			}
		},
	})
	a.activeWire.Store(a.wire)
	a.metrics.attachWebSockets(func() (httpapi.WebSocketStats, int) {
		stats := a.wire.WebSocketStats()
		return stats, stats.Clients
	}, remoteAdapter)
	a.metrics.startHeartbeat()
	a.startTerminalReap(requestContext)
	a.server = &http.Server{
		Handler: http.HandlerFunc(a.serveRequest), ReadHeaderTimeout: 10 * time.Second,
		BaseContext: func(net.Listener) context.Context { return requestContext },
	}
	ready = true
	return a, nil
}

func (a *App) Serve(listener net.Listener) error {
	a.logger.Info("gateway listening", "address", listener.Addr())
	err := a.server.Serve(listener)
	if errors.Is(err, http.ErrServerClosed) {
		return nil
	}
	return err
}

// Shutdown starts the one process shutdown and waits up to ctx's deadline.
// A timed-out caller may join again. The process retains ownership of its
// dependencies until all work using them has finished.
func (a *App) Shutdown(ctx context.Context) error {
	a.shutdownOnce.Do(func() {
		go func() {
			a.shutdownErr = a.shutdown(ctx)
			close(a.shutdownDone)
		}()
	})
	select {
	case <-a.shutdownDone:
		return a.shutdownErr
	case <-ctx.Done():
		select {
		case <-a.shutdownDone:
			return a.shutdownErr
		default:
			return ctx.Err()
		}
	}
}

func (a *App) shutdown(grace context.Context) error {
	drained := a.requests.stop()
	a.cancelHTTP()
	a.wire.Close()
	// Bound the transport drain so a stalled connection leaves time for wake
	// settlement. Canceling requests also interrupts work like manual compaction.
	httpGrace, cancelHTTPGrace := context.WithTimeout(grace, time.Second)
	err := a.server.Shutdown(httpGrace)
	if err != nil {
		if errors.Is(err, httpGrace.Err()) {
			err = nil
		}
		err = errors.Join(err, a.server.Close())
	}
	cancelHTTPGrace()
	a.terminal.Shutdown()
	<-a.terminalReapDone
	<-drained
	a.wire.WaitListFlushes()
	a.fleet.Close()
	if a.services.Drain != nil {
		err = errors.Join(err, a.services.Drain(grace))
	}
	settlement := context.WithoutCancel(grace)
	if a.services.Close != nil {
		err = errors.Join(err, a.services.Close(settlement))
	}
	a.pool.Close()
	err = errors.Join(err, a.metrics.close(settlement), a.db.Close())
	if a.logSink != nil {
		err = errors.Join(err, a.logSink.Close())
	}
	return errors.Join(err, a.coreLock.close())
}

func (a *App) setSetup(problems []settings.Problem) {
	lines := []string{fmt.Sprintf("网关处于修复模式（配置不可用，共 %d 条问题）：", len(problems))}
	for _, problem := range problems[:min(len(problems), 10)] {
		path := "<document>"
		if problem.Path != nil {
			path = *problem.Path
		}
		lines = append(lines, "- "+path+": "+problem.Message)
	}
	if len(problems) > 10 {
		lines = append(lines, fmt.Sprintf("……另有 %d 条问题。", len(problems)-10))
	}
	lines = append(lines, "运行 `wing` 打开设置面板修复，或 `wing config doctor` 查看详情。")
	a.state.Store(&state{policy: httpapi.Policy{Setup: true, SetupDetail: strings.Join(lines, "\n")}, problems: problems})
}

func (a *App) configuredState(config *settings.Config, registry *commands.Registry, failures map[string]error) *state {
	auth := config.Gateway().Auth
	keys := make([]httpapi.APIKey, 0, len(auth.Keys))
	for _, key := range auth.Keys {
		keys = append(keys, httpapi.APIKey{Key: key.Key, Role: key.Role})
	}
	rules, warnings := tools.CompileBashRules(config.Values().SafeCommandPatterns)
	for _, warning := range warnings {
		a.logger.Warn("compile Bash auto-approval rule", "error", warning)
	}
	return &state{config: config, commands: registry, bashRules: rules, providerFailures: failures, policy: httpapi.Policy{
		AuthEnabled: auth.Enabled, Keys: keys,
	}}
}
