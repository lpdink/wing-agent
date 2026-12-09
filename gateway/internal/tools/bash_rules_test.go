package tools

import "testing"

func TestBashRulesMatchPortablePythonSemantics(t *testing.T) {
	for _, test := range []struct {
		pattern, command    string
		allowed, diagnostic bool
	}{
		{`^printf `, " \tprintf hello\n", true, false},
		{`^[[:alpha:]]+$`, "printf", false, true},
		{`(?U)^printf`, "printf", false, true},
		{`^\p{L}+$`, "printf", false, true},
		{`(?i)^[A-Z]+$`, "printf", true, false},
		{`(?i)^[^i]+$`, "İ", false, false},
		{`^\W+$`, "é", false, false},
		{`prefix\Z`, "not-prefix", true, false},
		{`^\S+\S$`, "ab\vcd", false, false},
		{`^[^p]`, "\x1cprintf", false, false},
		{`^p{,3}$`, "p{,3}", false, true},
		{`(?=printf)`, "printf", false, true},
	} {
		rules, diagnostics := CompileBashRules([]string{test.pattern})
		if rules.Allows(test.command) != test.allowed || (len(diagnostics) != 0) != test.diagnostic {
			t.Errorf("%q on %q: allowed=%t diagnostics=%v", test.pattern, test.command, rules.Allows(test.command), diagnostics)
		}
	}
}

func TestBashRulesDoNotApproveFromAfterRejectedPattern(t *testing.T) {
	rules, diagnostics := CompileBashRules([]string{`^echo `, `[`, `^printf `})
	if len(diagnostics) != 1 || !rules.Allows("echo ok") || rules.Allows("printf denied") {
		t.Fatalf("before=%t after=%t diagnostics=%v", rules.Allows("echo ok"), rules.Allows("printf denied"), diagnostics)
	}
}
