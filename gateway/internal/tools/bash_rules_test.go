package tools

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/tools/pyregex"
)

func TestBashRulesMatchPythonSemantics(t *testing.T) {
	for _, test := range []struct {
		pattern, command    string
		allowed, diagnostic bool
	}{
		{`^printf `, " \tprintf hello\n", true, false},
		{`^[[:alpha:]]+$`, "printf", false, false},
		{`(?U)^printf`, "printf", false, true},
		{`^\p{L}+$`, "printf", false, true},
		{`(?i)^[A-Z]+$`, "printf", true, false},
		{`(?i)^[^i]+$`, "İ", false, false},
		{`^\W+$`, "é", false, false},
		{`prefix\Z`, "not-prefix", true, false},
		{`^\S+\S$`, "ab\vcd", false, false},
		{`^[^p]`, "\x1cprintf", false, false},
		{`^p{,3}$`, "ppp", true, false},
		{`(?=printf)`, "printf", true, false},
		{`(?!printf)\A\w+`, "print", true, false},
		{`(?!printf)\A\w+`, "printf", false, false},
		{`^(?P<项>\w+) (?P=项)$`, "蓝 蓝", true, false},
		{`(?i)^(Σ)\1$`, "Σς", false, false},
		{`(?i)^(Σ)\1$`, "Σσ", true, false},
	} {
		rules, diagnostics := CompileBashRules([]string{test.pattern})
		if rules.Allows(test.command) != test.allowed || (len(diagnostics) != 0) != test.diagnostic {
			t.Errorf("%q on %q: allowed=%t diagnostics=%v", test.pattern, test.command, rules.Allows(test.command), diagnostics)
		}
	}
}

func TestBashRulesStopAtInvalidPattern(t *testing.T) {
	rules, diagnostics := CompileBashRules([]string{`^echo `, `[`, `^printf `})
	allowed, err := rules.check(t.Context(), "printf denied")
	if len(diagnostics) != 1 || !rules.Allows("echo ok") || allowed || err == nil || !strings.Contains(err.Error(), "[1]") {
		t.Fatalf("before=%t after=%t diagnostics=%v err=%v", rules.Allows("echo ok"), allowed, diagnostics, err)
	}
}

func TestBashPythonRulesUseTheNormalConfirmationAndTimingPaths(t *testing.T) {
	rules, diagnostics := CompileBashRules([]string{`\A(?=printf )(?!printf blocked)(?P<prefix>printf) (?P<arg>\w+) (?P=arg)\Z`})
	if len(diagnostics) > 0 {
		t.Fatal(diagnostics)
	}
	asks, starts := 0, 0
	inv := Invocation{CWD: t.TempDir(), TempDir: t.TempDir(), BashRules: rules,
		Ask: askFunc(func(context.Context, string, []Question, time.Duration) (string, error) {
			asks++
			return "Dangerous command: n", nil
		}),
		MeasureBash: func(budget time.Duration) func() {
			starts++
			if budget != time.Second {
				t.Fatalf("process budget = %v", budget)
			}
			return nil
		},
	}
	out, err := bash(t.Context(), inv, json.RawMessage(`{"command":"printf blue blue","timeout":1}`))
	if err != nil || !strings.HasSuffix(out.Content, "\nblue") || asks != 0 || starts != 1 {
		t.Fatalf("allowed: %+v %v, asks=%d starts=%d", out, err, asks, starts)
	}
	_, err = bash(t.Context(), inv, json.RawMessage(`{"command":"printf blocked blocked","timeout":1}`))
	if err == nil || err.Error() != "❌ Command rejected by user." || asks != 1 || starts != 1 {
		t.Fatalf("blocked: %v, asks=%d starts=%d", err, asks, starts)
	}
}

func TestBashRulesBacktrackingDeadlineCannotReachLaterRules(t *testing.T) {
	rules, diagnostics := CompileBashRules([]string{`^(?:(a|aa)+)z\1$`, `a`})
	if len(diagnostics) > 0 {
		t.Fatal(diagnostics)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 30*time.Millisecond)
	defer cancel()
	start := time.Now()
	allowed, err := rules.check(ctx, strings.Repeat("a", 100)+"!")
	if allowed || !errors.Is(err, context.DeadlineExceeded) && !errors.Is(err, pyregex.ErrMatchTimeout) || time.Since(start) > time.Second {
		t.Fatalf("allowed=%t err=%v elapsed=%v", allowed, err, time.Since(start))
	}
}
