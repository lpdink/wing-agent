// Command wing-gateway runs the native Wing Gateway HTTP and WebSocket server.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"os/signal"
	"runtime/debug"
	"strconv"
	"sync"
	"syscall"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/app"
)

// Release builds can set these through -ldflags -X.
var version, commit string

func main() {
	code, termination := run(os.Args[1:])
	if termination == syscall.SIGTERM {
		// Return the signal status expected by process supervisors after shutdown
		// has finished. A numeric exit cannot encode it.
		if err := syscall.Kill(os.Getpid(), syscall.SIGTERM); err == nil {
			time.Sleep(time.Second)
		}
		code = 128 + int(syscall.SIGTERM)
	}
	os.Exit(code)
}

func run(args []string) (int, os.Signal) {
	flags := flag.NewFlagSet("wing-gateway", flag.ContinueOnError)
	var host string
	var port int
	flags.StringVar(&host, "H", "", "listen host (default from config.yaml)")
	flags.StringVar(&host, "host", "", "listen host (default from config.yaml)")
	flags.IntVar(&port, "p", 0, "listen port (default from config.yaml)")
	flags.IntVar(&port, "port", 0, "listen port (default from config.yaml)")
	if err := flags.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0, nil
		}
		return 2, nil
	}
	if flags.NArg() != 0 {
		fmt.Fprintln(os.Stderr, "wing-gateway: unexpected positional arguments")
		return 2, nil
	}
	buildVersion, buildCommit := identity()
	options := app.Options{
		WingHome: os.Getenv("WING_HOME"), SessionsPath: os.Getenv("WING_SESSIONS_PATH"),
		Version: buildVersion, Commit: buildCommit, AdjustFDLimit: true,
	}
	flags.Visit(func(f *flag.Flag) {
		switch f.Name {
		case "H", "host":
			options.Host = &host
		case "p", "port":
			options.Port = &port
		}
	})

	signals := make(chan os.Signal, 1)
	signal.Notify(signals, os.Interrupt, syscall.SIGTERM)
	defer signal.Stop(signals)
	defer signal.Reset(syscall.SIGTERM)
	requested := make(chan struct{})
	options.Shutdown = sync.OnceFunc(func() { close(requested) })
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	gateway, err := app.New(ctx, options)
	if err != nil {
		fmt.Fprintln(os.Stderr, "wing-gateway:", err)
		if errors.Is(err, app.ErrInstanceLocked) {
			return 75, nil
		}
		return 1, nil
	}
	address := net.JoinHostPort(gateway.Endpoint.Host, strconv.Itoa(gateway.Endpoint.Port))
	listener, err := net.Listen("tcp", address)
	if err != nil {
		reportListenError(os.Stderr, gateway.Endpoint.Port, err)
		stop(gateway)
		return 1, nil
	}
	served := make(chan error, 1)
	go func() { served <- gateway.Serve(listener) }()

	var termination os.Signal
	select {
	case termination = <-signals:
	case <-requested:
		termination = syscall.SIGTERM
	case err = <-served:
		if err != nil {
			fmt.Fprintln(os.Stderr, "wing-gateway:", err)
		}
	}
	stop(gateway)
	if err != nil {
		return 1, nil
	}
	return 0, termination
}

func reportListenError(w io.Writer, port int, err error) {
	if errors.Is(err, syscall.EADDRINUSE) {
		fmt.Fprintf(w, "❌ 端口 %d 已被占用，请指定其他端口或释放占用。\n", port)
	}
	fmt.Fprintln(w, "wing-gateway:", err)
}

func stop(gateway *app.App) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	err := gateway.Shutdown(ctx)
	if err != nil && errors.Is(err, ctx.Err()) {
		fmt.Fprintln(os.Stderr, "wing-gateway: shutdown grace period expired, waiting for pending work to settle")
		err = gateway.Shutdown(context.Background())
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "wing-gateway: shutdown:", err)
	}
}

func identity() (string, string) {
	currentVersion, currentCommit := version, commit
	if info, ok := debug.ReadBuildInfo(); ok {
		if currentVersion == "" && info.Main.Version != "(devel)" {
			currentVersion = info.Main.Version
		}
		if currentCommit == "" {
			currentCommit = vcsCommit(info.Settings)
		}
	}
	return currentVersion, currentCommit
}

// Use the same seven-character revision as the CLI and make build-go when no commit was injected.
func vcsCommit(settings []debug.BuildSetting) string {
	for _, setting := range settings {
		if setting.Key == "vcs.revision" {
			return setting.Value[:min(7, len(setting.Value))]
		}
	}
	return ""
}
