package pyregex

import (
	"bytes"
	"encoding/json"
	"fmt"
	"math/rand/v2"
	"os"
	"os/exec"
	"strings"
	"testing"
)

type oracleCase struct {
	Pattern string
	Inputs  []string
}

type oracleResult struct {
	Matches []bool
	Error   string
}

// TestCPythonParity exercises the production matcher against Python itself.
// Set WING_TEST_PYTHON to the baseline Python 3.12 executable to enable it.
func TestCPythonParity(t *testing.T) {
	python := os.Getenv("WING_TEST_PYTHON")
	if python == "" {
		t.Skip("set WING_TEST_PYTHON to compare with CPython 3.12")
	}
	cases := oracleCases()
	if path := os.Getenv("WING_TEST_PYTHON_REGEX_CASES"); path != "" {
		extra, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		var additional []oracleCase
		if err := json.Unmarshal(extra, &additional); err != nil {
			t.Fatal(err)
		}
		cases = append(cases, additional...)
	}
	data, err := json.Marshal(cases)
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(t.Context(), python, "-B", "testdata/oracle.py")
	cmd.Stdin = bytes.NewReader(data)
	output, err := cmd.Output()
	if err != nil {
		if exit, ok := err.(*exec.ExitError); ok {
			t.Fatalf("Python oracle: %v\n%s", err, exit.Stderr)
		}
		t.Fatal(err)
	}
	var wanted []oracleResult
	if err := json.Unmarshal(output, &wanted); err != nil {
		t.Fatal(err)
	}
	if len(wanted) != len(cases) {
		t.Fatalf("oracle cases %d, want %d", len(wanted), len(cases))
	}
	comparisons, valid, invalid := 0, 0, 0
	for i, item := range cases {
		re, err := Compile(item.Pattern)
		want := wanted[i]
		if (err != nil) != (want.Error != "") {
			t.Errorf("compile %q: Go=%v Python=%q", item.Pattern, err, want.Error)
			continue
		}
		if err != nil {
			invalid++
			continue
		}
		valid++
		for j, input := range item.Inputs {
			comparisons++
			got, err := re.Search(t.Context(), input)
			if err != nil || got != want.Matches[j] {
				t.Errorf("re.search(%q,%q): Go=%t,%v Python=%t", item.Pattern, input, got, err, want.Matches[j])
			}
		}
	}
	t.Logf("%d searches, %d valid patterns and %d invalid patterns against CPython", comparisons, valid, invalid)
}

func oracleCases() []oracleCase {
	patterns := []string{
		`(?=blue)\w+`, `^(?!red)\w+$`, `(?<=色)蓝`, `(?<!红)蓝`, `(?<=ab|bc)c`, `(?<!ab|bc)c`, `(ab)(?<=\1)c`,
		`\A(\w+)\s+\1\Z`, `(?P<项>\w+)-(?P=项)`, `(?P<first>a)(b)\1\2`, `(?i)^(Σ)\1$`, `(?i)^(i)\1$`, `(?ai)^(k)\1$`, `(?i)^[^i]$`, `(?i)^[a-z]$`,
		`\A\b\w+\b\Z`, `(?a)\b\w+\b`, `(?u:\w)(?a:\w)`, `^\B`, `\B$`, `(?a)\B`, `\b`, `\B`, `^\W+$`, `^[\W\d]$`,
		`^\d+$`, `^\D+$`, `(?a)^\d+$`, `^\s+$`, `^\S+$`, `^[\D\s]$`, `(?a)^\s+$`, `(?ai:^k$)`, `(?i-m:^k$)`,
		`\Ablue\Z`, `^blue$`, `(?m)^blue$`, `(?s)blue.*red`, `(?m)^[^\r\n]*$`, `^blue$\n`, `\n$`, `(?m)^\n$`,
		`(a)?(?(1)b|c)`, `(?P<a>a)?(?(a)b|c)`, `(?(1)a|b)(c)`, `(a?)*?(?(1)x|z)`, `(a|)*(?(1)x|z)`, `(a(b)?)+(?(2)x|z)`, `(?:(a)|b)*(?(1)x|z)`,
		`(?=(a|ab))\1c`, `(?<=(a))\1`, `(?<!(a))b(?(1)c|x)`, `(?=(a+))a(?(1)b|x)`, `(?=(a)|(b))\2`, `\A(a|ab){1}+c\Z`, `(?>a|ab)c`, `a++a`, `a*?a`, `a{,3}`, `a{,}`, `a{3,}`, `a{2}b`,
		`(a?|b)+b`, `(?:|b){1,4}+b`, `(?:a?){3}`, `[[:alpha:]]`, `[[]`, `[]]`, `[a-]`, `[^]]`, `[^\W]`, `a(?# untouched )*`, "(?x) a # comment\n (?-x: ) b", `(?x)(?# comment) (?i) a`, `(?x)a # comment`,
		`^\N{LATIN SMALL LETTER SHARP S}$`, `^\N{line feed}$`, `^\N{HANGUL SYLLABLE GA}$`, `^\N{CJK UNIFIED IDEOGRAPH-04E00}$`, `^\N{NUSHU CHARACTER-1B170}$`, `^\141\u03a3\U0001f600$`, `^\N{NULL}$`, `^\N{BELL}$`, `^\N{KELVIN SIGN}$`,
		`(`, `[`, `[z-a]`, `(?P<x>a)(?P<x>b)`, `(?P=missing)`, `(?<=a+)`, `(?<=(a)\1)b`, `(?U)a`, `\p{L}`, `\z`, `(?L)a`, `(?a)(?u)a`, `(?:a)(?i)b`, `a{9,2}`, `^+`, `a**`, `a? ?`, `(?x)a * ?`, `\400`, `\9`, `\N{KEYCAP DIGIT ONE}`, `(?P<١>a)`, `(?(+1)a|b)(c)`, `(?(١)a|b)(c)`, `(?(1)a|b|c)(d)`, `^\N{CJK UNIFIED IDEOGRAPH-4e00}$`,
	}
	inputs := []string{"", "blue", "red", "red blue", "blue\n", "\nblue\nred", " blue red  ", "\n", "\r\n", "\u2028", "\u2029", "\x1c", "\x00", "🔔", "é", "e\u0301", "Ⅷ", "²", "١", "7", "१2", "\u2003", "\u00a0", "\u0085", "é_", "éa", "ｘ", "中", "a\u0301b", "a\u200cb", "色蓝", "红蓝", "一", "가", "𛅰", "ß", "i", "I", "İ", "ı", "ſ", "K", "Σς", "Σσ", "iİ", "iı", "Kk", "sé sé", "蓝-蓝", "[]", "a]", "[a]", "]", "[", "-", "blue\nred", "aΣ😀", "abab", "c", "ab", "abc", "ac", "ax", "z", "x", "b", "bc", "bbc", "bz", "bb", "bbx", "bbz", "aab", "aaaa", "aaaaa", "a b", "axbd", "abcabc"}
	var cases []oracleCase
	for _, pattern := range patterns {
		cases = append(cases, oracleCase{pattern, inputs})
	}

	rng := rand.New(rand.NewPCG(5825, 7179))
	atoms := []string{`a`, `b`, `.`, `[^a]`, `\w`, `\W`, `\b`, `(?:a|ab)`, `(?:|b)`, `(?:a|)`, `(?:a?)`, `(?=a)`, `(?!b)`, `(?<=a)`, `(?<!b)`, `(?i:ſ)`, `(?a:\b)`}
	quants := []string{"", "", "?", "*", "+", "*?", "?+", "{0,2}", "{2,3}?", "{2,}+"}
	for range 600 {
		item := func() string { return atoms[rng.IntN(len(atoms))] + quants[rng.IntN(len(quants))] }
		pattern := fmt.Sprintf(`(?:(%s)%s|%s)%s`, item(), item(), item(), item())
		if rng.IntN(2) == 0 {
			pattern = pattern + `(?(1)\1|a)`
		}
		if rng.IntN(2) == 0 {
			pattern = `\A` + pattern + `\Z`
		}
		cases = append(cases, oracleCase{pattern, inputs[:48]})
	}
	for _, flags := range []string{"", "i", "a", "ai"} {
		for _, atom := range []string{`[a-z]`, `[\W\S]`, `[İı-ſ]`, `[^İ]`, `[Σς]`, `[^Kk]`, `[\wͅ]`, `\d`, `\s`, `\w`, `\B`, `\b`} {
			cases = append(cases, oracleCase{strings.TrimPrefix("(?"+flags+")", "(?)") + atom, inputs})
		}
	}
	return cases
}

func TestPythonSearchSemantics(t *testing.T) {
	for _, test := range []struct {
		pattern, input string
		match          bool
	}{
		{`\A(?=abc)[a-z]+\Z`, "abc", true},
		{`(?<=ab)c`, `xabc`, true},
		{`(?<!ab)c`, `xabc`, false},
		{`(?P<项>\w+)(?P=项)`, `蓝蓝`, true},
		{`\A(a)(b)\2\1\Z`, `abba`, true},
		{`(?i)^(Σ)\1$`, `Σς`, false},
		{`(?i)^i$`, `İ`, true},
		{`(?a:\b)a`, `éa`, true},
		{`\ba`, `éa`, false},
		{`^\w$`, `²`, true},
		{`^\w$`, "\u0301", false},
		{`^\s$`, "\x1c", true},
		{`(?a)^\s$`, "\x1c", false},
		{`^blue$`, "blue\n", true},
		{`\Ablue\Z`, "blue\n", false},
		{`(?>a|ab)c`, `abc`, false},
		{`(a)?(?(1)b|c)`, `cc`, true},
		{`\N{CJK UNIFIED IDEOGRAPH-04E00}`, `一`, true},
		{`\N{NULL}`, "\x00", true},
		{`\N{HANGUL SYLLABLE GA}`, "가", true},
		{`\A(?=x){4000000000}x\Z`, "x", true},
		{`\A(?=x){4000000000}x\Z`, "y", false},
	} {
		re, err := Compile(test.pattern)
		if err != nil {
			t.Errorf("compile %q: %v", test.pattern, err)
			continue
		}
		got, err := re.Search(t.Context(), test.input)
		if err != nil || got != test.match {
			t.Errorf("search %q on %q = %t, %v; want %t", test.pattern, test.input, got, err, test.match)
		}
	}
}
