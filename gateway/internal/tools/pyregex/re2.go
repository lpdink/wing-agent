package pyregex

import (
	"fmt"
	"regexp"
	"strings"
	"unicode"
	"unicode/utf8"
)

func re2Expression(expr expression) (string, bool) {
	var out strings.Builder
	if !appendRE2(&out, expr) {
		return "", false
	}
	return out.String(), true
}

// appendRE2 emits a linear-time pattern only for nodes whose search semantics
// survive translation. Captures are unnecessary unless a reference uses them.
func appendRE2(out *strings.Builder, expr expression) bool {
	for i, seq := range expr {
		if i != 0 {
			out.WriteByte('|')
		}
		for _, p := range seq {
			if p.possessive || p.min > 1000 || p.max != unbounded && p.max > 1000 {
				return false
			}
			if !p.atom.appendRE2(out) {
				return false
			}
			switch {
			case p.min == 1 && p.max == 1:
			case p.min == 0 && p.max == unbounded:
				out.WriteByte('*')
			case p.min == 1 && p.max == unbounded:
				out.WriteByte('+')
			case p.min == 0 && p.max == 1:
				out.WriteByte('?')
			case p.max == unbounded:
				fmt.Fprintf(out, "{%d,}", p.min)
			default:
				fmt.Fprintf(out, "{%d,%d}", p.min, p.max)
			}
			if p.lazy && (p.min != 1 || p.max != 1) {
				out.WriteByte('?')
			}
		}
	}
	return true
}

func (a atom) appendRE2(out *strings.Builder) bool {
	switch a.kind {
	case literal:
		if a.fl&ignoreCase != 0 || !utf8.ValidRune(a.ch) {
			return false
		}
		out.WriteString(regexp.QuoteMeta(string(a.ch)))
	case dot:
		if a.fl&dotAll != 0 {
			out.WriteString("(?s:.)")
		} else {
			out.WriteByte('.')
		}
	case assertion:
		switch a.ch {
		case 'A':
			out.WriteString(`\A`)
		case 'Z':
			out.WriteString(`\z`)
		case '^', '$':
			if a.fl&multiline != 0 {
				fmt.Fprintf(out, "(?m:%c)", a.ch)
			} else if a.ch == '^' {
				out.WriteString(`\A`)
			} else {
				out.WriteString(`\z`)
			}
		case 'b':
			if a.fl&ascii == 0 {
				return false
			}
			out.WriteString(`\b`)
		default:
			return false
		}
	case group:
		if a.atomic {
			return false
		}
		out.WriteString("(?:")
		if !appendRE2(out, a.body) {
			return false
		}
		out.WriteByte(')')
	case characterSet:
		if a.fl&ignoreCase != 0 {
			return false
		}
		out.WriteByte('[')
		if a.negative {
			out.WriteByte('^')
		}
		for _, term := range a.set {
			if term.category == 0 {
				if !utf8.ValidRune(term.lo) || !utf8.ValidRune(term.hi) {
					return false
				}
				writeRange(out, term.lo, term.hi)
			} else if !appendCategoryRE2(out, term.category, a.fl) {
				return false
			}
		}
		out.WriteByte(']')
	default:
		return false
	}
	return true
}

func writeRange(out *strings.Builder, lo, hi rune) {
	fmt.Fprintf(out, `\x{%x}`, lo)
	if lo != hi {
		fmt.Fprintf(out, `-\x{%x}`, hi)
	}
}

func appendCategoryRE2(out *strings.Builder, cat rune, fl flags) bool {
	if fl&ascii == 0 && unicode.Version == "15.0.0" {
		switch cat {
		case 'w':
			out.WriteString(`\pL\pN_`)
			return true
		case 'd':
			out.WriteString(`\p{Nd}`)
			return true
		case 'D':
			out.WriteString(`\P{Nd}`)
			return true
		}
	}
	var ranges []runeRange
	switch cat | 0x20 {
	case 'w':
		ranges = wordRanges[:]
		if fl&ascii != 0 {
			ranges = []runeRange{{'0', '9'}, {'A', 'Z'}, {'_', '_'}, {'a', 'z'}}
		}
	case 'd':
		ranges = digitRanges[:]
		if fl&ascii != 0 {
			ranges = []runeRange{{'0', '9'}}
		}
	case 's':
		ranges = spaceRanges[:]
		if fl&ascii != 0 {
			ranges = []runeRange{{'\t', '\r'}, {' ', ' '}}
		}
	}
	if cat < 'a' {
		var start rune
		for _, interval := range ranges {
			if start < interval.lo {
				writeRange(out, start, interval.lo-1)
			}
			start = interval.hi + 1
		}
		if start <= utf8.MaxRune {
			writeRange(out, start, utf8.MaxRune)
		}
	} else {
		for _, interval := range ranges {
			writeRange(out, interval.lo, interval.hi)
		}
	}
	return len(ranges) > 0
}
