package app

import (
	"github.com/lpdink/wing-agent/gateway/internal/fleet"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
)

// NewFleet binds discovery to the gateway's current operational settings.
func (a *App) NewFleet(resolve func(*settings.Config) fleet.Config) *fleet.Supervisor {
	return fleet.New(a.ctx, func() fleet.Config {
		current := a.state.Load()
		if current.policy.Setup || current.config == nil {
			return fleet.Config{}
		}
		return resolve(current.config)
	}, a.logger)
}
