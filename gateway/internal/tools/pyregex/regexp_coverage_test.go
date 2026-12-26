package pyregex

import (
	"context"
	"errors"
	"strings"
	"testing"
)

func TestCoveragePythonRegexRejectsInvalidPatterns(t *testing.T) {
	for _, test := range []struct {
		pattern, reason string
	}{
		{`(?#no end`, "unterminated comment"}, {`(?<name>a)`, "unknown extension"},
		{`(?P=x`, "missing )"}, {`(?Pfoo)`, "unknown extension"},
		{`(?P<name`, "missing >"}, {`(?P<9a>x)`, "bad character in group name"},
		{`(?P<x>a)(?P<x>b)`, "redefinition of group name"}, {`(?P=lost)`, "invalid group reference"},
		{`(?(`, "missing )"}, {`(?(x)a)`, "invalid group reference"}, {`(?(0)a)`, "invalid group reference"},
		{`(?(12345678901234567890)a)`, "invalid group reference"}, {`(?(9)a)`, "invalid group reference"},
		{`(?<=(?(1)a|b))`, "invalid group reference in lookbehind"},
		{`(a)(?(1)b|c|d)`, "more than two branches"}, {`(?`, "unexpected end of pattern"},
		{`(?a-u:a)`, "incompatible type flags"}, {`(?u)(?a)a`, "incompatible type flags"},
		{`(?i--m:a)`, "missing flag"}, {`(?i-:a)`, "invalid inline flags"},
		{`(?z:a)`, "unknown extension"}, {`a(?i)b`, "invalid inline flags"},
		{`(a\1)`, "cannot refer to an open group"}, {`(?<=(a)\1)b`, "same lookbehind"},
		{`(?<=a+)b`, "requires fixed-width pattern"}, {`{1}`, "nothing to repeat"},
		{`+a`, "nothing to repeat"}, {`^+`, "nothing to repeat"}, {`a*{2}`, "multiple repeat"},
		{`a{4,3}`, "min repeat greater than max repeat"}, {`a{4294967296}`, "repetition number too large"},
		{`[a-`, "unterminated character set"}, {`[a-\xG1]`, "incomplete escape"},
		{`[\d-a]`, "bad character range"}, {`[\B]`, "bad escape"}, {`[\8]`, "bad escape"},
		{`\`, "bad escape at end"}, {`\q`, "bad escape"}, {`\xA`, "incomplete escape"},
		{`\U00110000`, "bad Unicode escape"}, {`\N`, "missing {"}, {`\N{`, "missing }"},
		{`\N{IMPOSSIBLE Unicode name}`, "undefined character name"}, {`\777`, "octal escape outside range"},
		{`(a)\11`, "invalid group reference"},
	} {
		t.Run(test.pattern, func(t *testing.T) {
			_, err := Compile(test.pattern)
			if err == nil || !strings.Contains(err.Error(), test.reason) {
				t.Fatalf("compile error %v, want %q", err, test.reason)
			}
		})
	}
}

func TestCoveragePythonRegexScopedClassesAndBacktracking(t *testing.T) {
	for _, test := range []struct {
		pattern, matches, misses string
	}{
		{`\A\a[\b]\f\r\t\v\x2b\077\0\Z`, "\a\b\f\r\t\v+?\x00", "\a\b\f\n\t\v+?\x00"},
		{`\A\N{BELL}\N{NUSHU CHARACTER-1B170}\N{CJK UNIFIED IDEOGRAPH-04E00}\U0001F600\Z`, "🔔𛅰一😀", "🔔𛅰一"},
		{`\A[\x41-\x43-][^\W][\D\s]\Z`, "-中\t", "-中7"},
		{`\A(?a:[^\W])(?u:\w)\Z`, "a中", "中中"},
		{`\A(?s:a.b)(?-s:a.b)\Z`, "a\nbaab", "a\nba\nb"},
		{`(?m)^blue$`, "before\nblue\nafter", "before\nblueish\nafter"},
		{`\A(?i:[a-z])(?-i:[a-z])\Z`, "Kk", "kK"},
		{`\A(?ai:[a-z])[a-z]\Z`, "Kk", "Kk"},
		{`\A(?P<a>a)?(?(a)b)c\Z`, "abc", "ac"},
		{`\A(?P<a>a)?(?(a)b)c\Z`, "c", "bc"},
		{`\A(a(b)?)+(?(2)x|z)\Z`, "abax", "abaz"},
		{`\A(a|ab){1}+c\Z`, "ac", "abc"},
		{`\A(a|ab){1}c\Z`, "abc", "abbc"},
		{`\A(?:a?){3}b\Z`, "aab", "aaaab"},
		{`\A(?>a|ab)c\Z`, "ac", "abc"},
		{`\A(ab)(?<=\1)c\Z`, "abc", "abac"},
		{`(?<!ab|bc)c`, " aac", " abc"},
		{`\A(?=(a+))a(?(1)b|x)\Z`, "ab", "ax"},
		{`\A(?=(a)|(b))\2\Z`, "b", "a"},
		{`\A(?<!(a))b(?(1)c|x)\Z`, "bx", "bc"},
		{`\A(?# comment with \) inside )a{,2}b\Z`, "aab", "aaab"},
		{`\Afoo{broken}\Z`, "foo{broken}", "foobroken"},
		{`\A\B!\B\Z`, "!", "a"},
	} {
		t.Run(test.pattern, func(t *testing.T) {
			pattern, err := Compile(test.pattern)
			if err != nil {
				t.Fatal(err)
			}
			for _, input := range []struct {
				text string
				want bool
			}{{test.matches, true}, {test.misses, false}} {
				if got, err := pattern.Search(t.Context(), input.text); err != nil || got != input.want {
					t.Errorf("search %q = %t, %v, want %t", input.text, got, err, input.want)
				}
			}
		})
	}
}

func TestCoveragePythonRegexHonorsCanceledSearch(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	for _, expression := range []string{`literal`, `(?=literal)`} {
		pattern, err := Compile(expression)
		if err != nil {
			t.Fatal(err)
		}
		if found, err := pattern.Search(ctx, "literal"); found || !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled %q search = %t, %v", expression, found, err)
		}
	}
}
