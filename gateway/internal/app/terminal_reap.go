package app

import (
	"context"
	"time"
)

const terminalReapInterval = time.Minute

func (a *App) startTerminalReap(ctx context.Context) {
	a.terminalReapDone = make(chan struct{})
	go func() {
		defer close(a.terminalReapDone)
		periodic(ctx, terminalReapInterval, terminalReapInterval, func() {
			if a.state.Load().policy.Setup {
				return
			}
			started := time.Now()
			a.terminal.Reap(started)
			a.metrics.observeBackgroundJob(ctx, "terminal-reap", started, nil)
		})
	}()
}
