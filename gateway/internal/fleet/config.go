package fleet

import "time"

const LocalAlias = "local"

// Config contains the effective Fleet settings after gateway validation.
// Its slices and map are read-only during reconciliation.
type Config struct {
	Enabled        bool
	Include        []string
	Exclude        []string
	RemotePort     int
	ProbeInterval  time.Duration
	ConnectTimeout time.Duration
	Hosts          map[string]HostConfig
}

type HostConfig struct {
	Hostname string
	User     string
	Port     int
	APIKey   string
}
