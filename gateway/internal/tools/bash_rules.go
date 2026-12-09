package tools

import (
	"fmt"
	"regexp"
	"strings"
	"unicode"
	"unicode/utf8"
)

// BashRules is an immutable set of portable auto-approval patterns. The zero
// value requires confirmation for every nonempty command.
type BashRules struct{ expressions []bashPattern }

type bashPattern struct {
	re         *regexp.Regexp
	asciiOnly  bool
	spaceClass bool
}

// CompileBashRules returns the portable prefix and diagnostics for incompatible
// patterns. A rejected rule stops auto-approval from reaching later rules, as
// an invalid Python pattern would. The settings adapter publishes rules and
// diagnostics together on boot and reload.
func CompileBashRules(patterns []string) (BashRules, []error) {
	var rules BashRules
	var diagnostics []error
	for i, text := range patterns {
		pattern, err := compileBashPattern(text)
		if err != nil {
			diagnostics = append(diagnostics, fmt.Errorf("safe_command_patterns[%d]: %w", i, err))
			continue
		}
		if len(diagnostics) == 0 {
			rules.expressions = append(rules.expressions, pattern)
		}
	}
	return rules, diagnostics
}

// Allows checks the trimmed command with Python re.search semantics for the
// supported subset. Inputs outside that subset still go through confirmation.
func (rules BashRules) Allows(command string) bool {
	command = strings.TrimFunc(command, func(r rune) bool { return unicode.IsSpace(r) || r >= 0x1c && r <= 0x1f })
	if command == "" {
		return true
	}
	for _, pattern := range rules.expressions {
		if pattern.asciiOnly && !isASCII(command) {
			continue
		}
		if pattern.spaceClass && strings.ContainsAny(command, "\v\x1c\x1d\x1e\x1f") {
			continue
		}
		if pattern.re.MatchString(command) {
			return true
		}
	}
	return false
}

func compileBashPattern(text string) (bashPattern, error) {
	var pattern bashPattern
	var translated strings.Builder
	classStart := -1
	for i := 0; i < len(text); i++ {
		c := text[i]
		suffix := text[i:]
		if c == '\\' && i+1 < len(text) {
			i++
			escape := text[i]
			switch {
			case escape == 'Z' && classStart < 0:
				translated.WriteString(`\z`)
				continue
			case escape == 's' || escape == 'S':
				pattern.asciiOnly, pattern.spaceClass = true, true
			case strings.ContainsRune("dDwWbB", rune(escape)):
				pattern.asciiOnly = true
			case strings.ContainsRune(`Aabfnrtv.^$*+?{}[]()|\-`, rune(escape)):
			default:
				return bashPattern{}, fmt.Errorf("escape \\%c requires Python regex semantics", escape)
			}
			translated.WriteByte(c)
			translated.WriteByte(escape)
			continue
		}
		if c == '[' {
			if classStart >= 0 {
				return bashPattern{}, fmt.Errorf("nested or POSIX character class requires confirmation")
			}
			classStart = i
		} else if c == ']' && classStart >= 0 {
			// A closing bracket at the start (optionally following ^) is literal.
			first := classStart + 1
			if text[first] == '^' {
				first++
			}
			if i > first {
				classStart = -1
			}
		}
		if classStart < 0 && strings.HasPrefix(suffix, "(?") {
			flagEnd := strings.IndexAny(suffix, ":)")
			if flagEnd < 0 {
				return bashPattern{}, fmt.Errorf("unsupported Python regex group")
			}
			flags := suffix[2:flagEnd]
			if strings.Trim(flags, "ims-") != "" || suffix[flagEnd] == ')' && (i != 0 || flags == "" || strings.Contains(flags, "-")) {
				return bashPattern{}, fmt.Errorf("unsupported Python regex group or flag")
			}
			if strings.Contains(flags, "i") {
				if !isASCII(text) {
					return bashPattern{}, fmt.Errorf("Unicode case-insensitive pattern requires confirmation")
				}
				pattern.asciiOnly = true
			}
		}
		if classStart < 0 && strings.HasPrefix(suffix, "{,") {
			return bashPattern{}, fmt.Errorf("counted repetition without a lower bound requires Python regex semantics")
		}
		translated.WriteByte(c)
	}
	re, err := regexp.Compile(translated.String())
	if err != nil {
		return bashPattern{}, err
	}
	pattern.re = re
	return pattern, nil
}

func isASCII(s string) bool {
	for i := 0; i < len(s); i++ {
		if s[i] >= utf8.RuneSelf {
			return false
		}
	}
	return true
}
