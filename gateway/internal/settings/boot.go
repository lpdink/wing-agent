package settings

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

type BootFailure string

const (
	MissingFile     BootFailure = "missing_file"
	ParseError      BootFailure = "parse_error"
	InvalidConfig   BootFailure = "invalid"
	TemplateCreated BootFailure = "template_created"
)

type Endpoint struct {
	Host string
	Port int
}

type BootResult struct {
	Config   *Config
	Problems []Problem
	Reason   BootFailure
	Path     string
	Endpoint *Endpoint
	Detail   string
}

func (b BootResult) OK() bool { return b.Config != nil }

func DefaultEndpoint() Endpoint {
	gateway := catalog.child("gateway")
	port, _ := asInt(gateway.child("port").Default)
	return Endpoint{Host: gateway.child("host").Default.(string), Port: port}
}

// Boot reads a config from path and creates the setup template on first launch.
// Its endpoint is the best listener candidate from the raw file, even in setup mode.
func Boot(path string) BootResult {
	result := BootResult{Path: path, Problems: []Problem{}}
	raw, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		initial := map[string]any{"providers": []any{}, "agents": []any{}}
		if err := atomicWrite(path, []byte(bootTemplate())); err != nil {
			result.Reason = MissingFile
			result.Detail = fmt.Sprintf("config.yaml 不存在，模板也写不出来：%v", err)
			result.Problems = append(result.Problems, documentProblem(result.Detail))
			return result
		}
		_, result.Problems = Validate(initial)
		result.Reason = TemplateCreated
		result.Detail = "Config file not found, created template: " + path
		return result
	}
	if err != nil {
		result.Reason = ParseError
		result.Detail = fmt.Sprintf("config.yaml 读不出来：%v", err)
		result.Problems = append(result.Problems, documentProblem(result.Detail))
		return result
	}
	mapping, err := parseConfig(raw)
	if err != nil {
		result.Reason = ParseError
		result.Detail = err.Error() + " (" + path + ")"
		result.Problems = append(result.Problems, documentProblem(err.Error()))
		return result
	}
	endpoint := endpointOf(mapping)
	result.Endpoint = &endpoint
	if bad := nonStringKeys(mapping); bad != "" {
		result.Reason = InvalidConfig
		result.Detail = "config.yaml 顶层键必须是字符串，实得：" + bad
		result.Problems = append(result.Problems, documentProblem(result.Detail))
		return result
	}
	values := splitKnown(catalog, mapping, "", nil).(map[string]any)
	result.Config, result.Problems = Validate(values)
	if !result.OK() {
		result.Reason = InvalidConfig
		if len(mapping) == 0 {
			result.Detail = "Config file is empty: " + path
		} else {
			result.Detail = "Invalid config: " + result.Problems[0].Message
		}
	}
	return result
}

func parseConfig(raw []byte) (yamlMapping, error) {
	value, err := parseYAML(raw)
	if err != nil {
		return nil, fmt.Errorf("config.yaml 不是合法 YAML：%w", err)
	}
	if value == nil {
		return yamlMapping{}, nil
	}
	if mapping, ok := value.(yamlMapping); ok {
		return mapping, nil
	}
	return nil, fmt.Errorf("config.yaml 顶层必须是映射，实得 %s", yamlType(value))
}

func nonStringKeys(mapping yamlMapping) string {
	var bad []string
	for _, entry := range mapping {
		if _, ok := entry.key.(string); !ok {
			if len(bad) == 5 {
				return strings.Join(bad, ", ") + "…"
			}
			bad = append(bad, pythonScalar(entry.key))
		}
	}
	return strings.Join(bad, ", ")
}

func endpointOf(mapping yamlMapping) Endpoint {
	fallback := DefaultEndpoint()
	var gateway yamlMapping
	for _, entry := range mapping {
		if entry.key == "gateway" {
			gateway, _ = entry.value.(yamlMapping)
			break
		}
	}
	endpoint := fallback
	for _, entry := range gateway {
		switch entry.key {
		case "host":
			host, ok := entry.value.(string)
			if !ok || host == "" {
				return fallback
			}
			endpoint.Host = host
		case "port":
			port, ok := entry.value.(int)
			if !ok || port < 0 || port > 65535 {
				return fallback
			}
			endpoint.Port = port
		}
	}
	return endpoint
}

func bootTemplate() string {
	return "# wing-agent configuration — $WING_HOME/core/config.yaml\n\n# ── Providers\nproviders: []\n\n# ── Agents\nagents: []\n"
}

// ConfigPath resolves the settings file in the supplied WING_HOME. An empty
// argument selects the default home. The caller supplies any environment override.
func ConfigPath(wingHome string) (string, error) {
	if wingHome == "" {
		home, err := os.UserHomeDir()
		if err != nil {
			return "", err
		}
		wingHome = filepath.Join(home, ".wing")
	}
	path, err := expandUser(wingHome)
	if err != nil {
		return "", err
	}
	return filepath.Abs(filepath.Join(path, "core", "config.yaml"))
}
