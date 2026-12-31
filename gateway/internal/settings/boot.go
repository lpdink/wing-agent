package settings

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"

	"github.com/lpdink/wing-agent/gateway/internal/settings/resourcepath"
	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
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

func initialValues() map[string]any {
	return map[string]any{"providers": []any{}, "agents": []any{}}
}

// Compare against the same bytes Boot writes, including comments and whitespace.
var initialTemplate = sync.OnceValue(func() string {
	text, _, _ := emitConfig(initialValues(), nil)
	return text
})

// Boot reads a config from path and creates the setup template on first launch.
// Its endpoint is the best listener candidate from the raw file, even in setup mode.
func Boot(path string) BootResult {
	return boot(path, atomicCreate)
}

func boot(path string, create func(string, []byte) error) BootResult {
	result := BootResult{Path: path, Problems: []Problem{}}
	raw, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		createErr := create(path, []byte(initialTemplate()))
		switch {
		case createErr == nil:
			_, result.Problems = Validate(initialValues())
			result.Reason = TemplateCreated
			result.Detail = "Config file not found, created template: " + path
			return result
		case errors.Is(createErr, os.ErrExist):
			raw, err = os.ReadFile(path)
		default:
			result.Reason = MissingFile
			result.Detail = fmt.Sprintf("config.yaml 不存在，模板也写不出来：%v", createErr)
			result.Problems = append(result.Problems, documentProblem(result.Detail))
			return result
		}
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
	values := splitKnown(catalog, mapping, "", nil).(map[string]any)
	if bad := nonStringKeys(mapping); bad != "" {
		result.Reason = InvalidConfig
		result.Detail = "config.yaml 顶层键必须是字符串，实得：" + bad
		result.Problems = append(result.Problems, documentProblem(result.Detail))
		return result
	}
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

func parseConfig(raw []byte) (yamlvalue.Mapping, error) {
	value, err := yamlvalue.ParseDocument(raw)
	if err != nil {
		return nil, fmt.Errorf("config.yaml 不是合法 YAML：%w", err)
	}
	if value == nil {
		return yamlvalue.Mapping{}, nil
	}
	if mapping, ok := yamlvalue.Resolve(value).(yamlvalue.Mapping); ok {
		return mapping, nil
	}
	return nil, fmt.Errorf("config.yaml 顶层必须是映射，实得 %s", yamlType(value))
}

func nonStringKeys(mapping yamlvalue.Mapping) string {
	var bad []string
	for _, entry := range mapping {
		if _, ok := entry.Key.(string); !ok {
			if len(bad) == 5 {
				return strings.Join(bad, ", ") + "…"
			}
			bad = append(bad, yamlvalue.String(entry.Key))
		}
	}
	return strings.Join(bad, ", ")
}

func endpointOf(mapping yamlvalue.Mapping) Endpoint {
	fallback := DefaultEndpoint()
	var gateway yamlvalue.Mapping
	for _, entry := range mapping {
		if entry.Key == "gateway" {
			gateway, _ = yamlvalue.Resolve(entry.Value).(yamlvalue.Mapping)
			break
		}
	}
	endpoint := fallback
	for _, entry := range gateway {
		switch entry.Key {
		case "host":
			host, ok := entry.Value.(string)
			if !ok || host == "" {
				return fallback
			}
			endpoint.Host = host
		case "port":
			port, ok := entry.Value.(int)
			if !ok || port < 0 || port > 65535 {
				return fallback
			}
			endpoint.Port = port
		}
	}
	return endpoint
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
	path, err := resourcepath.ExpandUser(wingHome)
	if err != nil {
		return "", err
	}
	return filepath.Abs(filepath.Join(path, "core", "config.yaml"))
}
