package pyregex

import (
	"strconv"
	"strings"
	"unicode/utf8"
)

func (p *parser) parseSet() ([]classTerm, bool, error) {
	negate := p.eat('^')
	var terms []classTerm
	for p.more() {
		if len(terms) > 0 && p.eat(']') {
			return terms, negate, nil
		}
		term, err := p.setTerm()
		if err != nil {
			return nil, false, err
		}
		if p.eat('-') {
			if p.eat(']') {
				return append(terms, term, classTerm{lo: '-', hi: '-'}), negate, nil
			}
			end, err := p.setTerm()
			if err != nil {
				return nil, false, err
			}
			if term.category != 0 || end.category != 0 || term.lo > end.lo {
				return nil, false, p.err("bad character range")
			}
			term.hi = end.lo
		}
		terms = append(terms, term)
	}
	return nil, false, p.err("unterminated character set")
}

func (p *parser) setTerm() (classTerm, error) {
	c := p.take()
	if c < 0 {
		return classTerm{}, p.err("unterminated character set")
	}
	if c == '\\' {
		term, _, err := p.escape(true)
		return term, err
	}
	return classTerm{lo: c, hi: c}, nil
}

func (p *parser) escape(inSet bool) (classTerm, atomKind, error) {
	c := p.take()
	var err error
	switch c {
	case -1:
		err = p.err("bad escape at end of pattern")
	case 'W', 'w', 'D', 'd', 'S', 's':
		return classTerm{category: c}, characterSet, nil
	case 'A', 'Z', 'B':
		if inSet {
			err = p.err("bad escape \\%c", c)
			break
		}
		return classTerm{lo: c}, assertion, nil
	case 'b':
		if !inSet {
			return classTerm{lo: c}, assertion, nil
		}
		c = '\b'
	case 'a':
		c = '\a'
	case 'f':
		c = '\f'
	case 'n':
		c = '\n'
	case 'r':
		c = '\r'
	case 't':
		c = '\t'
	case 'v':
		c = '\v'
	case 'x':
		c, err = p.hex(2)
	case 'u':
		c, err = p.hex(4)
	case 'U':
		c, err = p.hex(8)
	case 'N':
		if !p.eat('{') {
			err = p.err("missing { in named escape")
			break
		}
		var name string
		name, err = p.until('}')
		if err == nil {
			var found bool
			c, found = lookupName(name)
			if !found {
				err = p.err("undefined character name %q", name)
			}
		}
	default:
		if decimal(c) {
			return p.numericEscape(c, inSet)
		}
		if c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' {
			err = p.err("bad escape \\%c", c)
		}
	}
	return classTerm{lo: c, hi: c}, literal, err
}

func (p *parser) hex(digits int) (rune, error) {
	start := p.pos
	for range digits {
		if !strings.ContainsRune("0123456789abcdefABCDEF", p.peek()) {
			return 0, p.err("incomplete escape")
		}
		p.pos++
	}
	n, err := strconv.ParseUint(string(p.source[start:p.pos]), 16, 32)
	if err != nil || n > utf8.MaxRune {
		return 0, p.err("bad Unicode escape")
	}
	return rune(n), nil
}

func (p *parser) numericEscape(first rune, inSet bool) (classTerm, atomKind, error) {
	octal := func(c rune) bool { return c >= '0' && c <= '7' }
	if inSet && !octal(first) {
		return classTerm{}, literal, p.err("bad escape \\%c", first)
	}
	if inSet || first == '0' || octal(first) && len(p.source)-p.pos >= 2 && octal(p.source[p.pos]) && octal(p.source[p.pos+1]) {
		value := first - '0'
		for range 2 {
			if !octal(p.peek()) {
				break
			}
			value = value*8 + p.take() - '0'
		}
		if value > 255 {
			return classTerm{}, literal, p.err("octal escape outside range 0-0o377")
		}
		return classTerm{lo: value, hi: value}, literal, nil
	}
	id := int(first - '0')
	if decimal(p.peek()) {
		id = id*10 + int(p.take()-'0')
	}
	return classTerm{lo: rune(id)}, reference, p.backreference(id)
}
