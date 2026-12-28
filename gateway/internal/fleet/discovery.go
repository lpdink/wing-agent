package fleet

import (
	"crypto/sha256"
	"encoding/json"
	"errors"
	"log/slog"
	"os"
	"os/user"
	"path"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"unicode"

	"github.com/lpdink/wing-agent/gateway/internal/settings/resourcepath"
)

var (
	aliasPattern     = regexp.MustCompile(`^[A-Za-z0-9_.][A-Za-z0-9_.-]*$`)
	directivePattern = regexp.MustCompile(`^\s*([A-Za-z][A-Za-z0-9]*)(?:\s*=\s*|\s+)(.*)$`)
	hostPattern      = strings.NewReplacer(`\`, `\\`, "[", `\[`)
	includeVariable  = regexp.MustCompile(`\$\{([^}]+)\}`)
)

type hostSpec struct {
	alias, hostname, user string
	port                  int
	hasUser               bool
	override              HostConfig
	sshRevision           [sha256.Size]byte
}

type directive struct {
	name     string
	args     []string
	includes []*sshConfig
}

type sshConfig struct {
	lines  []directive
	common []int
	exact  map[string][]int
}

func readSSHConfig(filename, root string, parents []string, log *slog.Logger) *sshConfig {
	config := &sshConfig{exact: make(map[string][]int)}
	if len(parents) > 16 {
		return config
	}
	resolved, err := filepath.EvalSymlinks(filename)
	if err == nil && slices.Contains(parents, resolved) {
		return config
	}
	var data []byte
	if err == nil {
		data, err = os.ReadFile(resolved)
	}
	if err != nil {
		if !errors.Is(err, os.ErrNotExist) {
			log.Warn("Could not read SSH config", "path", filename, "error", err)
		}
		return config
	}
	parents = append(parents, resolved)
	var exactHost string
	for line := range strings.SplitSeq(strings.ToValidUTF8(string(data), "\uFFFD"), "\n") {
		match := directivePattern.FindStringSubmatch(line)
		if match == nil {
			continue
		}
		args, ok := splitSSHArgs(match[2])
		if !ok {
			continue
		}
		entry := directive{name: strings.ToLower(match[1]), args: args}
		switch entry.name {
		case "host", "match":
			exactHost = ""
			if entry.name == "host" && len(args) == 1 && aliasPattern.MatchString(args[0]) {
				exactHost = strings.ToLower(args[0])
			}
		case "include":
			for _, pattern := range args {
				for _, included := range sshIncludes(root, pattern) {
					entry.includes = append(entry.includes, readSSHConfig(included, root, parents, log))
				}
			}
		}
		position := len(config.lines)
		config.lines = append(config.lines, entry)
		if exactHost == "" {
			config.common = append(config.common, position)
		} else {
			config.exact[exactHost] = append(config.exact[exactHost], position)
		}
	}
	return config
}

func sshIncludes(root, pattern string) []string {
	missing := false
	pattern = includeVariable.ReplaceAllStringFunc(pattern, func(variable string) string {
		value, ok := os.LookupEnv(variable[2 : len(variable)-1])
		missing = missing || !ok
		return value
	})
	if missing {
		return nil
	}
	paths, err := resourcepath.Match(root, pattern, false)
	if err != nil {
		return nil
	}
	slices.Sort(paths)
	return paths
}

func splitSSHArgs(value string) ([]string, bool) {
	var args []string
	var word strings.Builder
	var quote rune
	var escaped, inWord bool
	for _, char := range value {
		switch {
		case escaped:
			if quote == '"' && char != '"' && char != '\\' {
				word.WriteByte('\\')
			}
			word.WriteRune(char)
			escaped = false
		case char == '\\' && quote != '\'':
			escaped, inWord = true, true
		case quote != 0:
			if char == quote {
				quote = 0
			} else {
				word.WriteRune(char)
			}
		case char == '#' || unicode.IsSpace(char):
			if inWord {
				args = append(args, word.String())
				word.Reset()
				inWord = false
			}
			if char == '#' {
				return args, true
			}
		case char == '\'' || char == '"':
			quote, inWord = char, true
		default:
			word.WriteRune(char)
			inWord = true
		}
	}
	if inWord {
		args = append(args, word.String())
	}
	return args, quote == 0 && !escaped
}

func (c *sshConfig) aliases(aliases map[string]bool) {
	for _, entry := range c.lines {
		if entry.name == "host" {
			for _, alias := range entry.args {
				if alias != LocalAlias && alias != "." && alias != ".." && aliasPattern.MatchString(alias) && matchesHost(alias, entry.args, false) {
					aliases[alias] = true
				}
			}
		}
		for _, included := range entry.includes {
			included.aliases(aliases)
		}
	}
}

// forAlias merges literal and common directives in SSH option precedence order.
func (c *sshConfig) forAlias(alias string, visit func(directive)) {
	common, exact := c.common, c.exact[strings.ToLower(alias)]
	for _, position := range common {
		for len(exact) > 0 && exact[0] < position {
			visit(c.lines[exact[0]])
			exact = exact[1:]
		}
		visit(c.lines[position])
	}
	for _, position := range exact {
		visit(c.lines[position])
	}
}

func matchesGlob(value, pattern string) bool {
	// Fleet globs use fnmatch syntax: ! negates a class, and backslash is literal.
	pattern = strings.ReplaceAll(pattern, `\`, `\\`)
	var translated strings.Builder
	for i := 0; i < len(pattern); i++ {
		if pattern[i] != '[' {
			translated.WriteByte(pattern[i])
			continue
		}
		start := i + 1
		negated := start < len(pattern) && pattern[start] == '!'
		if negated {
			start++
		}
		end := start
		if end < len(pattern) && pattern[end] == ']' {
			end++
		}
		for end < len(pattern) && pattern[end] != ']' {
			end++
		}
		if end == len(pattern) {
			translated.WriteString(`\[`)
			continue
		}
		translated.WriteByte('[')
		if negated {
			translated.WriteByte('^')
		}
		for offset, char := range pattern[start:end] {
			if char == '^' || char == ']' || (char == '-' && (offset == 0 || start+offset == end-1)) {
				translated.WriteByte('\\')
			}
			translated.WriteRune(char)
		}
		translated.WriteByte(']')
		i = end
	}
	matched, _ := path.Match(translated.String(), value)
	return matched
}

func matchesHost(value string, patterns []string, caseSensitive bool) bool {
	if !caseSensitive {
		value = strings.ToLower(value)
	}
	allowed := false
	for _, pattern := range patterns {
		literal, negated := strings.CutPrefix(pattern, "!")
		if !caseSensitive {
			literal = strings.ToLower(literal)
		}
		matched, _ := path.Match(hostPattern.Replace(literal), value)
		if matched && negated {
			return false
		}
		allowed = allowed || matched
	}
	return allowed
}

type activation uint8

const (
	inactive activation = iota
	active
	dynamic
)

type effectiveConfig struct {
	alias, localUser string
	values           map[string]string
	declared         bool
	options          [][]string
}

func (e *effectiveConfig) match(args []string) activation {
	state := active
	for i := 0; i < len(args); i++ {
		condition, negated := strings.CutPrefix(args[i], "!")
		condition = strings.ToLower(condition)
		if condition == "all" {
			if negated {
				return inactive
			}
			continue
		}
		if condition == "canonical" || condition == "final" {
			state = dynamic
			continue
		}
		var pattern string
		if i+1 < len(args) {
			i++
			pattern = args[i]
		}
		var value string
		var known bool
		switch condition {
		case "host":
			value, known = strings.ReplaceAll(e.value("hostname", e.alias), "%h", e.alias), true
		case "originalhost":
			value, known = e.alias, true
		case "user":
			value, known = e.value("user", e.localUser), true
		case "localuser":
			value, known = e.localUser, true
		case "tagged":
			value, known = e.values["tag"], true
		default:
			known = false
		}
		if !known {
			state = dynamic
		} else if matchesHost(value, strings.Split(pattern, ","), condition != "host" && condition != "originalhost") == negated {
			return inactive
		}
	}
	return state
}

func (e *effectiveConfig) value(name, fallback string) string {
	if value, ok := e.values[name]; ok {
		return value
	}
	return fallback
}

func (e *effectiveConfig) read(config *sshConfig, enclosing activation) {
	current := enclosing
	config.forAlias(e.alias, func(entry directive) {
		switch entry.name {
		case "host":
			current = inactive
			if matchesHost(e.alias, entry.args, false) {
				current = enclosing
				if current == active && slices.ContainsFunc(entry.args, func(pattern string) bool {
					return strings.EqualFold(pattern, e.alias)
				}) {
					e.declared = true
				}
			}
		case "match":
			current = e.match(entry.args)
			if current == inactive || enclosing == inactive {
				current = inactive
			} else if current == dynamic || enclosing == dynamic {
				current = dynamic
				e.options = append(e.options, append([]string{entry.name}, entry.args...))
			}
		case "include":
			if current != inactive {
				for _, included := range entry.includes {
					e.read(included, current)
				}
			}
		default:
			if current != inactive && len(entry.args) != 0 {
				e.options = append(e.options, append([]string{entry.name}, entry.args...))
				if _, exists := e.values[entry.name]; current == active && !exists {
					e.values[entry.name] = entry.args[0]
				}
			}
		}
	})
}

func localUser() string {
	for _, name := range []string{"LOGNAME", "USER", "LNAME", "USERNAME"} {
		if value := os.Getenv(name); value != "" {
			return value
		}
	}
	if current, err := user.Current(); err == nil {
		return current.Username
	}
	return ""
}

func discoverHosts(filename string, config Config, log *slog.Logger) map[string]hostSpec {
	ssh := readSSHConfig(filename, filepath.Dir(filename), nil, log)
	aliases := make(map[string]bool)
	ssh.aliases(aliases)
	found := make(map[string]hostSpec)
	user := localUser()
	for alias := range aliases {
		matches := func(pattern string) bool { return matchesGlob(alias, pattern) }
		if (len(config.Include) > 0 && !slices.ContainsFunc(config.Include, matches)) || slices.ContainsFunc(config.Exclude, matches) {
			continue
		}
		override := config.Hosts[alias]
		effective := effectiveConfig{alias: alias, localUser: user, values: make(map[string]string)}
		if override.Hostname != "" {
			effective.values["hostname"] = override.Hostname
		}
		if override.User != "" {
			effective.values["user"] = override.User
		}
		effective.read(ssh, active)
		hostname := effective.values["hostname"]
		if !effective.declared || hostname == "" {
			continue
		}
		port := override.Port
		if port == 0 {
			port = config.RemotePort
		}
		// Compare the effective option sequence, including options OpenSSH evaluates itself.
		revision, _ := json.Marshal(effective.options)
		_, hasUser := effective.values["user"]
		found[alias] = hostSpec{alias: alias, hostname: strings.ReplaceAll(hostname, "%h", alias),
			user: effective.values["user"], hasUser: hasUser, port: port, override: override, sshRevision: sha256.Sum256(revision)}
	}
	return found
}
