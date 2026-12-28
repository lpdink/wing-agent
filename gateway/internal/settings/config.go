package settings

import (
	"bytes"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
)

// Config is an effective settings snapshot. Its accessors return separately owned values.
type Config struct {
	values Values
}

// Values is the effective configuration, with declared defaults and resolved types.
// It contains credentials and is intended for runtime assembly.
type Values struct {
	Providers          []ProviderConfig         `json:"providers"`
	Agents             []AgentConfig            `json:"agents"`
	Yolo               bool                     `json:"yolo"`
	Steer              bool                     `json:"steer"`
	ToolResultTruncate ToolResultTruncateConfig `json:"tool_result_truncate"`
	Images             ImagesConfig             `json:"images"`
	Files              FilesConfig              `json:"files"`
	Sessions           SessionsConfig           `json:"sessions"`
	Memory             MemoryConfig             `json:"memory"`
	Gateway            GatewayConfig            `json:"gateway"`
	Fleet              FleetConfig              `json:"fleet"`
	Commands           CommandsConfig           `json:"commands"`
	Log                LogConfig                `json:"log"`
	UserAgent          UserAgentConfig          `json:"user_agent"`
}

type ProviderConfig struct {
	Name              string          `json:"name"`
	Protocol          string          `json:"protocol"`
	BaseURL           string          `json:"base_url"`
	APIKey            string          `json:"api_key"`
	TimeoutFirstChunk float64         `json:"timeout_first_chunk"`
	TimeoutTotal      float64         `json:"timeout_total"`
	MaxConnections    *int            `json:"max_connections"`
	MaxRetries        int             `json:"max_retries"`
	MaxRetryDelay     float64         `json:"max_retry_delay"`
	ExplicitCacheMode bool            `json:"explicit_cache_mode"`
	ReasoningEffort   *string         `json:"reasoning_effort"`
	MaxTokens         int             `json:"max_tokens"`
	ExtraBody         json.RawMessage `json:"extra_body"`
	AnthropicVersion  string          `json:"anthropic_version"`
	Models            []ModelSpec     `json:"models"`
	ImageDelivery     *string         `json:"image_delivery"`
	ImageMaxBytes     *int            `json:"image_max_bytes"`
}

type ModelSpec struct {
	ID                  *string           `json:"id"`
	Name                string            `json:"name"`
	DisplayName         *string           `json:"display_name"`
	Description         *string           `json:"description"`
	ContextWindowTokens int               `json:"context_window_tokens"`
	KeepRecentTokens    int               `json:"keep_recent_tokens"`
	Capabilities        ModelCapabilities `json:"capabilities"`
}

type ModelCapabilities struct {
	Vision bool `json:"vision"`
}

func (m ModelSpec) EffectiveID() string {
	if m.ID != nil {
		return *m.ID
	}
	return m.Name
}

func (m ModelSpec) VisibleDisplayName() *string {
	if m.DisplayName == nil || strings.TrimSpace(*m.DisplayName) == "" {
		return nil
	}
	return clonePtr(m.DisplayName)
}

func (m ModelSpec) clone() ModelSpec {
	m.ID = clonePtr(m.ID)
	m.DisplayName = clonePtr(m.DisplayName)
	m.Description = clonePtr(m.Description)
	return m
}

type ModelRef struct {
	ID           string
	Name         string
	ProviderName string
	Spec         ModelSpec
}

type ModelGroup struct {
	Provider string
	Models   []ModelRef
}

type AgentConfig struct {
	Name         string   `json:"name"`
	Model        string   `json:"model"`
	Default      bool     `json:"default"`
	SystemPrompt string   `json:"system_prompt"`
	Tools        []string `json:"tools"`
	Skills       []string `json:"skills"`
	Rules        []string `json:"rules"`
	MaxTurns     *int     `json:"max_turns"`
	Yolo         *bool    `json:"yolo"`
}

type ToolResultTruncateConfig struct {
	MaxLength *int `json:"max_length"`
	KeepChars int  `json:"keep_chars"`
}

type ImagesConfig struct {
	MaxBytes           int `json:"max_bytes"`
	MaxEdge            int `json:"max_edge"`
	MaxImages          int `json:"max_images"`
	CountQuantum       int `json:"count_quantum"`
	RequestBudgetBytes int `json:"request_budget_bytes"`
	EvictQuantumBytes  int `json:"evict_quantum_bytes"`
}

type FilesConfig struct {
	MaxBytes int `json:"max_bytes"`
}

type SessionsConfig struct {
	Eviction EvictionConfig `json:"eviction"`
	Archive  ArchiveConfig  `json:"archive"`
}

type EvictionConfig struct {
	Enabled              bool    `json:"enabled"`
	IdleTTLSeconds       float64 `json:"idle_ttl_seconds"`
	SweepIntervalSeconds float64 `json:"sweep_interval_seconds"`
}

type ArchiveConfig struct {
	IdleDays             float64 `json:"idle_days"`
	SweepIntervalSeconds float64 `json:"sweep_interval_seconds"`
	StartupDelaySeconds  float64 `json:"startup_delay_seconds"`
}

type MemoryConfig struct {
	DreamIdleSeconds *float64 `json:"dream_idle_seconds"`
	IndexHistory     bool     `json:"index_history"`
}

type FleetConfig struct {
	Enabled               bool                       `json:"enabled"`
	Include               []string                   `json:"include"`
	Exclude               []string                   `json:"exclude"`
	RemotePort            int                        `json:"remote_port"`
	ProbeIntervalSeconds  float64                    `json:"probe_interval_seconds"`
	ConnectTimeoutSeconds float64                    `json:"connect_timeout_seconds"`
	Hosts                 map[string]FleetHostConfig `json:"hosts"`
}

type FleetHostConfig struct {
	Hostname *string `json:"hostname"`
	User     *string `json:"user"`
	Port     *int    `json:"port"`
	APIKey   string  `json:"api_key"`
}

type GatewayConfig struct {
	Host              string        `json:"host"`
	Port              int           `json:"port"`
	Auth              AuthConfig    `json:"auth"`
	CORS              CORSConfig    `json:"cors"`
	Metrics           MetricsConfig `json:"metrics"`
	RemoteToolTimeout float64       `json:"remote_tool_timeout"`
}

type AuthConfig struct {
	Enabled bool          `json:"enabled"`
	Keys    []APIKeyEntry `json:"keys"`
}

type APIKeyEntry struct {
	Key  string `json:"key"`
	Role string `json:"role"`
}

func (a AuthConfig) Verify(key string) (string, bool) {
	for _, entry := range a.Keys {
		if subtle.ConstantTimeCompare([]byte(entry.Key), []byte(key)) == 1 {
			return entry.Role, true
		}
	}
	return "", false
}

type CORSConfig struct {
	Origins []string `json:"origins"`
}

type MetricsConfig struct {
	Enabled bool `json:"enabled"`
}

type CommandsConfig struct {
	Paths []string `json:"paths"`
}

type LogConfig struct {
	Level string `json:"level"`
}

type UserAgentConfig struct {
	Preset string `json:"preset"`
}

func clonePtr[T any](v *T) *T {
	if v == nil {
		return nil
	}
	value := *v
	return &value
}

func (p ProviderConfig) clone() ProviderConfig {
	p.MaxConnections = clonePtr(p.MaxConnections)
	p.ReasoningEffort = clonePtr(p.ReasoningEffort)
	p.ImageDelivery = clonePtr(p.ImageDelivery)
	p.ImageMaxBytes = clonePtr(p.ImageMaxBytes)
	p.ExtraBody = bytes.Clone(p.ExtraBody)
	p.Models = slices.Clone(p.Models)
	for index := range p.Models {
		p.Models[index] = p.Models[index].clone()
	}
	return p
}

func (a AgentConfig) clone() AgentConfig {
	a.Tools = slices.Clone(a.Tools)
	a.Skills = slices.Clone(a.Skills)
	a.Rules = slices.Clone(a.Rules)
	a.MaxTurns = clonePtr(a.MaxTurns)
	a.Yolo = clonePtr(a.Yolo)
	return a
}

func cloneValue(value any) any {
	switch value := value.(type) {
	case map[string]any:
		out := maps.Clone(value)
		for key, item := range out {
			out[key] = cloneValue(item)
		}
		return out
	case []any:
		out := slices.Clone(value)
		for index, item := range out {
			out[index] = cloneValue(item)
		}
		return out
	case []byte:
		return slices.Clone(value)
	default:
		return value
	}
}

func (c *Config) Values() Values {
	v := c.values
	v.Providers = slices.Clone(v.Providers)
	for index := range v.Providers {
		v.Providers[index] = v.Providers[index].clone()
	}
	v.Agents = slices.Clone(v.Agents)
	for index := range v.Agents {
		v.Agents[index] = v.Agents[index].clone()
	}
	v.ToolResultTruncate.MaxLength = clonePtr(v.ToolResultTruncate.MaxLength)
	v.Memory.DreamIdleSeconds = clonePtr(v.Memory.DreamIdleSeconds)
	v.Fleet = c.Fleet()
	v.Gateway = c.Gateway()
	v.Commands.Paths = slices.Clone(v.Commands.Paths)
	return v
}

func (c *Config) Fleet() FleetConfig {
	fleet := c.values.Fleet
	fleet.Include = slices.Clone(fleet.Include)
	fleet.Exclude = slices.Clone(fleet.Exclude)
	fleet.Hosts = maps.Clone(fleet.Hosts)
	for alias, host := range fleet.Hosts {
		host.Hostname = clonePtr(host.Hostname)
		host.User = clonePtr(host.User)
		host.Port = clonePtr(host.Port)
		fleet.Hosts[alias] = host
	}
	return fleet
}

func (c *Config) Gateway() GatewayConfig {
	gateway := c.values.Gateway
	gateway.Auth.Keys = slices.Clone(gateway.Auth.Keys)
	gateway.CORS.Origins = slices.Clone(gateway.CORS.Origins)
	return gateway
}

func (c *Config) LookupProvider(name string) (ProviderConfig, bool) {
	for _, provider := range c.values.Providers {
		if provider.Name == name {
			return provider.clone(), true
		}
	}
	return ProviderConfig{}, false
}

func (p ProviderConfig) APIURL() string { return strings.TrimRight(p.BaseURL, "/") }

func (p ProviderConfig) extraBodyValues() map[string]any {
	var values map[string]any
	decoder := json.NewDecoder(bytes.NewReader(p.ExtraBody))
	decoder.UseNumber()
	_ = decoder.Decode(&values) // Already validated by Validate.
	return values
}

func (p ProviderConfig) ConfiguredThinking() bool {
	extra := p.extraBodyValues()
	if p.Protocol == "anthropic" {
		options, _ := extra["thinking"].(map[string]any)
		return options["type"] == "enabled"
	}
	value, exists := extra["enable_thinking"]
	if !exists {
		return true
	}
	switch value := value.(type) {
	case nil:
		return false
	case bool:
		return value
	case string:
		return value != ""
	case json.Number:
		return wirejson.Nonzero(value.String())
	case []any:
		return len(value) != 0
	case map[string]any:
		return len(value) != 0
	default:
		return true
	}
}

func (p ProviderConfig) LookupModel(name string) (ModelSpec, bool) {
	for _, spec := range p.Models {
		if spec.Name == name {
			return spec.clone(), true
		}
	}
	return ModelSpec{}, false
}

func modelRef(provider string, spec ModelSpec) ModelRef {
	return ModelRef{ID: spec.EffectiveID(), Name: spec.Name, ProviderName: provider, Spec: spec.clone()}
}

func (c *Config) LookupModel(id string) (ModelRef, bool) {
	id = strings.TrimSpace(id)
	for _, provider := range c.values.Providers {
		for _, spec := range provider.Models {
			if spec.EffectiveID() == id {
				return modelRef(provider.Name, spec), true
			}
		}
	}
	return ModelRef{}, false
}

// MatchModel checks an exact call name or effective ID within one provider
// without cloning or exposing the provider's settings.
func (c *Config) MatchModel(providerName, model string) (providerKnown, modelKnown bool) {
	for _, provider := range c.values.Providers {
		if provider.Name != providerName {
			continue
		}
		for _, spec := range provider.Models {
			if model == spec.Name || model == spec.EffectiveID() {
				return true, true
			}
		}
		return true, false
	}
	return false, false
}

func (c *Config) Identify(providerName, modelName string) (string, bool) {
	for _, provider := range c.values.Providers {
		if provider.Name == providerName {
			spec, ok := provider.LookupModel(modelName)
			return spec.EffectiveID(), ok
		}
	}
	return "", false
}

func (c *Config) ModelGroups() []ModelGroup {
	groups := make([]ModelGroup, 0, len(c.values.Providers))
	for _, provider := range c.values.Providers {
		group := ModelGroup{Provider: provider.Name, Models: make([]ModelRef, 0, len(provider.Models))}
		for _, spec := range provider.Models {
			group.Models = append(group.Models, modelRef(provider.Name, spec))
		}
		groups = append(groups, group)
	}
	return groups
}

func (c *Config) RequireModel(id string) (ModelRef, error) {
	if ref, ok := c.LookupModel(id); ok {
		return ref, nil
	}
	var refs []ModelRef
	for _, group := range c.ModelGroups() {
		refs = append(refs, group.Models...)
	}
	return ModelRef{}, fmt.Errorf("%s", unknownModelMessage(refs, id))
}

func (c *Config) LookupAgent(name string) (AgentConfig, bool) {
	for _, agent := range c.values.Agents {
		if agent.Name == name {
			return agent.clone(), true
		}
	}
	return AgentConfig{}, false
}

func (c *Config) Yolo() bool { return c.values.Yolo }

func (c *Config) RequireAgent(name *string) (AgentConfig, error) {
	if name == nil {
		return c.DefaultAgent(), nil
	}
	if agent, ok := c.LookupAgent(*name); ok {
		return agent, nil
	}
	names := make([]string, 0, len(c.values.Agents))
	for _, agent := range c.values.Agents {
		names = append(names, fmt.Sprintf("'%s'", agent.Name))
	}
	return AgentConfig{}, errors.New("Agent 模板 '" + *name + "' 不存在。可用模板: [" + strings.Join(names, ", ") + "]")
}

func (c *Config) DefaultAgent() AgentConfig {
	if len(c.values.Agents) == 0 {
		return AgentConfig{}
	}
	for _, agent := range c.values.Agents {
		if agent.Default {
			if agent.Name != "" {
				return agent.clone()
			}
			break
		}
	}
	return c.values.Agents[0].clone()
}
