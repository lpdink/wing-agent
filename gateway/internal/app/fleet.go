package app

import (
	"math"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/fleet"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
)

func fleetConfig(config settings.FleetConfig) fleet.Config {
	hosts := make(map[string]fleet.HostConfig, len(config.Hosts))
	for alias, host := range config.Hosts {
		target := fleet.HostConfig{APIKey: host.APIKey}
		if host.Hostname != nil {
			target.Hostname = *host.Hostname
		}
		if host.User != nil {
			target.User = *host.User
		}
		if host.Port != nil {
			target.Port = *host.Port
		}
		hosts[alias] = target
	}
	return fleet.Config{Enabled: config.Enabled, Include: config.Include, Exclude: config.Exclude,
		RemotePort: config.RemotePort, ProbeInterval: fleetDuration(config.ProbeIntervalSeconds),
		ConnectTimeout: fleetDuration(config.ConnectTimeoutSeconds), Hosts: hosts}
}

func fleetDuration(value float64) time.Duration {
	nanoseconds := value * float64(time.Second)
	if nanoseconds >= float64(math.MaxInt64) {
		return math.MaxInt64
	}
	return max(time.Nanosecond, time.Duration(nanoseconds))
}
