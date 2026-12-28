package conversation

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json/jsontext"
	"fmt"
	"os"
	"os/user"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"go.yaml.in/yaml/v3"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
)

const skillIntroduction = "# Agent Skills\n" +
	"The agent skills are a collection of folds of instructions, scripts, " +
	"and resources that you can load dynamically to improve performance " +
	"on specialized tasks. Each agent skill has a `SKILL.md` file in its " +
	"folder that describes how to use the skill. " +
	"Read its `SKILL.md` file if necessarily."

type ResourceSource struct {
	Path  string `json:"path"`
	Mtime string `json:"mtime,omitempty"`
	Size  *int64 `json:"size,omitempty"`
}

type RuleFile struct {
	Source  ResourceSource
	Content string
}

type Skill struct {
	Name        string
	Description string
	Source      ResourceSource
}

type Resources struct {
	Rules  []RuleFile
	Skills []Skill
}

type ResourcePatterns struct {
	Workspace string
	Rules     []string
	Skills    []string
}

// LoadResources captures file text and metadata once for discovery or reload.
// Diagnostics describe individually skipped rules or skills.
func LoadResources(patterns ResourcePatterns) (Resources, []error) {
	var resources Resources
	var diagnostics []error
	for _, pattern := range patterns.Rules {
		for _, path := range resourceMatches(resolveResourcePattern(patterns.Workspace, pattern), false) {
			content, err := readResource(path)
			if err != nil {
				diagnostics = append(diagnostics, err)
				continue
			}
			resources.Rules = append(resources.Rules, RuleFile{fileSource(path, path), content})
		}
	}
	seen := make(map[string]string)
	for _, pattern := range patterns.Skills {
		for _, path := range resourceMatches(resolveResourcePattern(patterns.Workspace, pattern), true) {
			if info, err := os.Stat(path); err != nil || !info.Mode().IsRegular() {
				continue
			}
			content, err := readResource(path)
			if err != nil {
				diagnostics = append(diagnostics, err)
				continue
			}
			name, description, err := parseSkill(content)
			if err != nil {
				diagnostics = append(diagnostics, fmt.Errorf("skill %s: %w", path, err))
				continue
			}
			dir := skillDirectory(path)
			if previous, ok := seen[name]; ok {
				diagnostics = append(diagnostics, fmt.Errorf("skill %q already loaded from %s, skipping %s", name, previous, dir))
				continue
			}
			seen[name] = dir
			source := joinResourcePath(dir, "SKILL.md")
			if info, err := os.Stat(source); err != nil || !info.Mode().IsRegular() {
				source = dir
			}
			resources.Skills = append(resources.Skills, Skill{name, description, fileSource(dir, source)})
		}
	}
	return resources, diagnostics
}

func readResource(path string) (string, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return "", err
	}
	if !utf8.Valid(data) {
		return "", fmt.Errorf("resource %s is not UTF-8", path)
	}
	return strings.NewReplacer("\r\n", "\n", "\r", "\n").Replace(string(data)), nil
}

func fileSource(display, path string) ResourceSource {
	source := ResourceSource{Path: display}
	if info, err := os.Stat(path); err == nil {
		size := info.Size()
		source.Size = &size
		source.Mtime = localISO(info.ModTime().Round(time.Microsecond))
	}
	return source
}

// Local timestamps in JSONL and file facts use local ISO time without an offset.
func localISO(stamp time.Time) string {
	stamp = stamp.In(time.Local)
	layout := "2006-01-02T15:04:05"
	if stamp.Nanosecond() != 0 {
		layout += ".000000"
	}
	return stamp.Format(layout)
}

var frontMatterBoundary = regexp.MustCompile(`(?m)^-{3,}[\t \n\v\f\r]*$`)

func parseSkill(content string) (string, string, error) {
	text := trimSpace(content)
	bounds := frontMatterBoundary.FindAllStringIndex(text, 2)
	if len(bounds) != 2 || bounds[0][0] != 0 {
		return "", "", fmt.Errorf("expected YAML front matter with name and description")
	}
	var node yaml.Node
	if err := yaml.Unmarshal([]byte(text[bounds[0][1]:bounds[1][0]]), &node); err != nil {
		return "", "", err
	}
	prepareSkillScalars(&node)
	var document map[string]any
	if err := node.Decode(&document); err != nil {
		return "", "", err
	}
	name, description := skillScalar(document["name"]), skillScalar(document["description"])
	if name == "" || description == "" {
		return "", "", fmt.Errorf("expected YAML front matter with name and description")
	}
	return name, description, nil
}

// Front matter uses YAML 1.1 implicit booleans. Keep decimal prompt text
// before decoding into a map can round a literal through float64.
func prepareSkillScalars(node *yaml.Node) {
	if node.Kind == yaml.ScalarNode && node.ShortTag() == "!!float" {
		number := strings.ReplaceAll(node.Value, "_", "")
		if token := jsontext.Value(number); token.Kind() == jsontext.KindNumber && token.IsValid() && wirejson.Nonzero(number) {
			node.Tag, node.Value = "!!str", number
		}
	}
	if node.Kind == yaml.ScalarNode && (node.Style == 0 || node.ShortTag() == "!!bool") {
		switch node.Value {
		case "yes", "Yes", "YES", "on", "On", "ON":
			node.Tag, node.Value = "!!bool", "true"
		case "no", "No", "NO", "off", "Off", "OFF":
			node.Tag, node.Value = "!!bool", "false"
		}
	}
	for _, child := range node.Content {
		prepareSkillScalars(child)
	}
}

func skillScalar(value any) string {
	switch value := value.(type) {
	case string:
		return value
	case bool:
		if value {
			return "True"
		}
	case int:
		if value != 0 {
			return fmt.Sprint(value)
		}
	case uint64:
		if value != 0 {
			return fmt.Sprint(value)
		}
	case int64:
		if value != 0 {
			return fmt.Sprint(value)
		}
	case float64:
		if value != 0 && finite(value) {
			return strconv.FormatFloat(value, 'g', -1, 64)
		}
	}
	return ""
}

func resolveResourcePattern(workspace, pattern string) string {
	if strings.HasPrefix(pattern, "~") {
		account, tail, _ := strings.Cut(pattern[1:], "/")
		var home string
		if account == "" {
			home, _ = os.UserHomeDir()
		} else if entry, err := user.Lookup(account); err == nil {
			home = entry.HomeDir
		}
		if home != "" {
			pattern = joinResourcePath(home, tail)
		}
	}
	if workspace == "" || filepath.IsAbs(pattern) {
		return pattern
	}
	// Remove literal dot components while retaining dot-dot.
	parts := strings.Split(pattern, "/")
	for _, part := range parts {
		if part != "." && part != "" {
			workspace = joinResourcePath(workspace, part)
		}
	}
	return workspace
}

func joinResourcePath(dir, name string) string {
	if dir == "" {
		return name
	}
	if name == "" {
		return dir
	}
	return strings.TrimRight(dir, "/") + "/" + name
}

func skillDirectory(path string) string {
	dir, _ := filepath.Split(path)
	if dir == "" {
		return "."
	}
	parts := strings.Split(dir, "/")
	parts = slices.DeleteFunc(parts, func(part string) bool { return part == "" || part == "." })
	joined := strings.Join(parts, "/")
	if filepath.IsAbs(path) {
		return "/" + joined
	}
	if joined == "" {
		return "."
	}
	return joined
}

func resourceMatches(pattern string, recursive bool) []string {
	if pattern == "" {
		return nil
	}
	components := strings.Split(pattern, "/")
	root := ""
	if filepath.IsAbs(pattern) {
		root, components = "/", components[1:]
	}
	directoriesOnly := strings.HasSuffix(pattern, "/")
	var matches []string
	var visit func(string, []string)
	visit = func(path string, remaining []string) {
		if len(remaining) == 0 {
			if path != "" {
				stat := os.Lstat
				if directoriesOnly {
					stat = os.Stat
					path = strings.TrimRight(path, "/") + "/"
				}
				if info, err := stat(path); err == nil && (!directoriesOnly || info.IsDir()) {
					matches = append(matches, path)
				}
			}
			return
		}
		part, tail := remaining[0], remaining[1:]
		if part == "" {
			visit(path, tail)
			return
		}
		if !strings.ContainsAny(part, "*?[") {
			visit(joinResourcePath(path, part), tail)
			return
		}
		dir := path
		if dir == "" {
			dir = "."
		}
		entries, err := os.ReadDir(dir)
		if err != nil {
			return
		}
		if recursive && part == "**" {
			visit(path, tail)
			for _, entry := range entries {
				if strings.HasPrefix(entry.Name(), ".") {
					continue
				}
				child := joinResourcePath(path, entry.Name())
				if info, err := os.Stat(child); err == nil && info.IsDir() {
					visit(child, remaining)
				} else if len(tail) == 0 {
					visit(child, nil)
				}
			}
			return
		}
		for _, entry := range entries {
			name := entry.Name()
			if strings.HasPrefix(name, ".") && !strings.HasPrefix(part, ".") {
				continue
			}
			if matchResourcePart(part, name) {
				visit(joinResourcePath(path, name), tail)
			}
		}
	}
	visit(root, components)
	slices.Sort(matches)
	return matches
}

func matchResourcePart(pattern, name string) bool {
	// Resource glob patterns treat a caret as part of the character set and use !
	// for negation. Outside character sets, backslashes are literal.
	var rewritten strings.Builder
	inClass := false
	for i := 0; i < len(pattern); i++ {
		char := pattern[i]
		switch {
		case char == '[' && !inClass:
			if !strings.Contains(pattern[i+1:], "]") {
				rewritten.WriteByte('\\')
			} else {
				inClass = true
			}
			rewritten.WriteByte(char)
			if inClass && i+1 < len(pattern) && pattern[i+1] == '!' {
				rewritten.WriteByte('^')
				i++
			} else if inClass && i+1 < len(pattern) && pattern[i+1] == '^' {
				rewritten.WriteByte('\\')
			}
			if inClass && i+1 < len(pattern) && pattern[i+1] == ']' {
				rewritten.WriteString(`\]`)
				i++
			}
		case char == ']' && inClass:
			inClass = false
			rewritten.WriteByte(char)
		case char == '\\':
			rewritten.WriteString(`\\`)
		default:
			rewritten.WriteByte(char)
		}
	}
	matched, _ := filepath.Match(rewritten.String(), name)
	return matched
}

func (rule RuleFile) promptBlock() string {
	return rule.Source.Path + "\n\n" + rule.Content
}

func (skill Skill) promptBlock() string {
	return fmt.Sprintf("## %s\n%s\nMore detail in: \"%s/SKILL.md\" ", skill.Name, skill.Description, skill.Source.Path)
}

func (resources Resources) SystemPrompt(base, appendText string) SystemPrompt {
	var rules, skills []string
	for _, rule := range resources.Rules {
		rules = append(rules, rule.promptBlock())
	}
	if len(resources.Skills) > 0 {
		skills = append(skills, skillIntroduction)
	}
	for _, skill := range resources.Skills {
		skills = append(skills, skill.promptBlock())
	}
	return SystemPrompt{base, appendText, strings.Join(rules, "\n\n"), strings.Join(skills, "\n")}
}

// Info renders the resource view served by the session's /skills command.
func (resources Resources) Info(patterns ResourcePatterns) string {
	var lines []string
	if len(patterns.Skills) > 0 {
		lines = append(lines, "📚 Skills patterns:")
		for _, pattern := range patterns.Skills {
			lines = append(lines, "  - "+pattern)
		}
		lines = append(lines, "")
	}
	if len(resources.Skills) > 0 {
		lines = append(lines, "已加载的 Skills:")
		for _, skill := range resources.Skills {
			lines = append(lines, "  "+skill.Name+": "+skill.Description)
		}
	} else {
		lines = append(lines, "暂无已加载的 Skills")
	}
	if len(patterns.Rules) > 0 {
		lines = append(lines, "", "Rules patterns:")
		for _, pattern := range patterns.Rules {
			lines = append(lines, "  - "+pattern)
		}
		if len(resources.Rules) == 0 {
			lines = append(lines, "暂无已加载的 Rules 文件")
		} else {
			lines = append(lines, "已加载的 Rules 文件:")
			for _, rule := range resources.Rules {
				lines = append(lines, "  "+rule.Source.Path)
			}
		}
	}
	return strings.Join(lines, "\n")
}

// SystemCachePart is a system-side segment ready for the request cache probe.
type SystemCachePart struct {
	Label  string          `json:"label"`
	SHA    string          `json:"sha"`
	Chars  int             `json:"chars"`
	Source *ResourceSource `json:"src,omitempty"`
}

func (resources Resources) CacheParts(base, appendText string) []SystemCachePart {
	var parts []SystemCachePart
	if base != "" {
		parts = append(parts, systemCachePart("system:base", base, nil))
	}
	if appendText != "" {
		parts = append(parts, systemCachePart("system:append", appendText, nil))
	}
	for _, rule := range resources.Rules {
		parts = append(parts, systemCachePart("rules:"+rule.Source.Path, rule.promptBlock(), &rule.Source))
	}
	for _, skill := range resources.Skills {
		parts = append(parts, systemCachePart("skills:"+skill.Name, skill.promptBlock(), &skill.Source))
	}
	return parts
}

func systemCachePart(label, text string, source *ResourceSource) SystemCachePart {
	quoted, _ := jsontext.AppendQuote(nil, text)
	digest := sha256.Sum256(quoted)
	return SystemCachePart{label, hex.EncodeToString(digest[:8]), utf8.RuneCountInString(text), source}
}
