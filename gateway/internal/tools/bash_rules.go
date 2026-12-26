package tools

import (
	"context"
	"fmt"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/tools/pyregex"
)

// BashRules holds the configured Python patterns in evaluation order. The
// zero value requires confirmation for every nonempty command.
type BashRules struct{ patterns []bashPattern }

type bashPattern struct {
	regexp *pyregex.Regexp
	err    error
}

// CompileBashRules prepares the hot settings snapshot and reports invalid
// rules by index. A search encounters an invalid rule only if earlier rules
// have not already matched, as with the Python configuration loop.
func CompileBashRules(patterns []string) (BashRules, []error) {
	rules := BashRules{patterns: make([]bashPattern, 0, len(patterns))}
	var diagnostics []error
	for i, text := range patterns {
		compiled, err := pyregex.Compile(text)
		if err != nil {
			err = fmt.Errorf("safe_command_patterns[%d]: %w", i, err)
			diagnostics = append(diagnostics, err)
		}
		rules.patterns = append(rules.patterns, bashPattern{regexp: compiled, err: err})
	}
	return rules, diagnostics
}

// Allows reports whether command matches an auto-approval rule. Invalid or
// timed-out searches cannot grant permission.
func (rules BashRules) Allows(command string) bool {
	allowed, err := rules.check(context.Background(), command)
	return err == nil && allowed
}

func (rules BashRules) check(ctx context.Context, command string) (bool, error) {
	command = strings.TrimFunc(command, pyregex.IsSpace)
	if command == "" {
		return true, nil
	}
	if len(rules.patterns) == 0 {
		return false, nil
	}
	budget, cancel := context.WithTimeout(ctx, pyregex.MatchTimeout)
	defer cancel()
	for i, pattern := range rules.patterns {
		if pattern.err != nil {
			return false, pattern.err
		}
		matched, err := pattern.regexp.Search(budget, command)
		if err != nil {
			return false, fmt.Errorf("safe_command_patterns[%d]: %w", i, err)
		}
		if matched {
			return true, nil
		}
	}
	return false, nil
}
