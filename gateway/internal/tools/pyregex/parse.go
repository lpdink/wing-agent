package pyregex

import (
	"fmt"
	"math"
	"strconv"
	"strings"
)

type flags uint8

const (
	ascii flags = 1 << iota
	ignoreCase
	multiline
	dotAll
	verbose
)

const unbounded = math.MaxInt

type expression [][]piece

type piece struct {
	atom             atom
	min, max         int
	lazy, possessive bool
}

type atomKind uint8

const (
	literal atomKind = iota
	characterSet
	dot
	assertion
	group
	look
	conditional
	reference
)

type atom struct {
	writesCapture bool
	kind          atomKind
	fl            flags
	ch            rune
	set           []classTerm
	negative      bool
	body          expression
	capture       int
	atomic        bool
	behind        int // width of a lookbehind, or -1 for lookahead
	width         width
}

type classTerm struct {
	lo, hi   rune
	category rune
}

type width struct{ min, max int }

type captureInfo struct {
	closed bool
	width  width
}

type parser struct {
	source        []rune
	pos, depth    int
	lookbehind    int
	global        flags
	globalUnicode bool
	names         map[string]int
	groups        []captureInfo
	conditions    []int
}

func (p *parser) more() bool { return p.pos < len(p.source) }
func (p *parser) peek() rune {
	if !p.more() {
		return -1
	}
	return p.source[p.pos]
}
func (p *parser) take() rune {
	c := p.peek()
	if c >= 0 {
		p.pos++
	}
	return c
}
func (p *parser) eat(c rune) bool {
	if p.peek() != c {
		return false
	}
	p.pos++
	return true
}
func (p *parser) err(msg string, args ...any) error {
	return fmt.Errorf("%s at position %d", fmt.Sprintf(msg, args...), p.pos)
}

// skip removes Python verbose whitespace and comments. Inline comments are
// removed before quantifiers as well as between atoms.
func (p *parser) skip(fl flags) error {
	for p.more() {
		if fl&verbose != 0 {
			if strings.ContainsRune(" \t\n\r\v\f", p.peek()) {
				p.pos++
				continue
			}
			if p.eat('#') {
				for p.more() && p.take() != '\n' {
				}
				continue
			}
		}
		if len(p.source)-p.pos >= 3 && string(p.source[p.pos:p.pos+3]) == "(?#" {
			p.pos += 3
			for p.more() && p.peek() != ')' {
				p.escapedToken()
			}
			if !p.eat(')') {
				return p.err("missing ), unterminated comment")
			}
			continue
		}
		break
	}
	return nil
}

func (p *parser) escapedToken() {
	if p.take() == '\\' && p.more() {
		p.pos++
	}
}

func (p *parser) expression(fl flags, root bool) (expression, error) {
	p.depth++
	defer func() { p.depth-- }()
	if p.depth > 500 {
		return nil, p.err("regex nesting too deep")
	}
	var expr expression
	for {
		var seq []piece
		for {
			if root {
				fl = p.global
			}
			if err := p.skip(fl); err != nil {
				return nil, err
			}
			if !p.more() || p.peek() == ')' || p.peek() == '|' {
				break
			}
			allowGlobal := root && len(expr) == 0 && len(seq) == 0
			a, directive, err := p.parseAtom(fl, allowGlobal)
			if err != nil {
				return nil, err
			}
			if directive {
				continue
			}
			if err := p.skip(fl); err != nil {
				return nil, err
			}
			item := piece{atom: a, min: 1, max: 1}
			if minCount, maxCount, ok, err := p.quantifier(); err != nil {
				return nil, err
			} else if ok {
				if a.kind == assertion {
					return nil, p.err("nothing to repeat")
				}
				item.min, item.max = minCount, maxCount
				item.lazy = p.eat('?')
				if !item.lazy {
					item.possessive = p.eat('+')
				}
				if err := p.skip(fl); err != nil {
					return nil, err
				}
				if _, _, again, err := p.quantifier(); err != nil {
					return nil, err
				} else if again {
					return nil, p.err("multiple repeat")
				}
			}
			seq = append(seq, item)
		}
		expr = append(expr, seq)
		if !p.eat('|') {
			return expr, nil
		}
	}
}

func (p *parser) parseAtom(fl flags, root bool) (atom, bool, error) {
	c := p.take()
	a := atom{kind: literal, ch: c, fl: fl, width: width{1, 1}}
	switch c {
	case '(':
		return p.parseGroup(fl, root)
	case '[':
		terms, negative, err := p.parseSet()
		a.kind, a.set, a.negative = characterSet, terms, negative
		return a, false, err
	case '\\':
		term, kind, err := p.escape(false)
		a.kind, a.ch = kind, term.lo
		switch kind {
		case characterSet:
			a.set = []classTerm{term}
		case assertion:
			a.width = width{}
		case reference:
			a.capture = int(term.lo)
			if err == nil {
				a.width = p.groups[a.capture].width
			}
		}
		return a, false, err
	case '^', '$':
		a.kind, a.width = assertion, width{}
	case '.':
		a.kind = dot
	case '*', '+', '?':
		return atom{}, false, p.err("nothing to repeat")
	case '{':
		p.pos--
		if _, _, ok, err := p.quantifier(); err != nil {
			return atom{}, false, err
		} else if ok {
			return atom{}, false, p.err("nothing to repeat")
		}
		p.pos++
	}
	return a, false, nil
}

func (p *parser) parseGroup(fl flags, root bool) (atom, bool, error) {
	a := atom{kind: group, fl: fl, behind: -1}
	var name string
	capturing := !p.eat('?')
	if !capturing {
		switch c := p.take(); c {
		case ':':
		case '>':
			a.atomic = true
		case '=', '!':
			a.kind, a.negative = look, c == '!'
		case '<':
			if !p.eat('=') {
				if !p.eat('!') {
					return atom{}, false, p.err("unknown extension ?<")
				}
				a.negative = true
			}
			a.kind, a.behind = look, 0
		case 'P':
			if p.eat('=') {
				name, err := p.identifier(')')
				if err != nil {
					return atom{}, false, err
				}
				id := p.names[name]
				if err := p.backreference(id); err != nil {
					return atom{}, false, err
				}
				return atom{kind: reference, fl: fl, capture: id, width: p.groups[id].width}, false, nil
			}
			if !p.eat('<') {
				return atom{}, false, p.err("unknown extension ?P")
			}
			var err error
			name, err = p.identifier('>')
			if err != nil {
				return atom{}, false, err
			}
			if p.names[name] != 0 {
				return atom{}, false, p.err("redefinition of group name %q", name)
			}
			capturing = true
		case '(':
			condition, err := p.until(')')
			if err != nil {
				return atom{}, false, err
			}
			id := p.names[condition]
			if id == 0 {
				if condition == "" || strings.IndexFunc(condition, func(r rune) bool { return !decimal(r) }) >= 0 {
					return atom{}, false, p.err("invalid group reference %q", condition)
				}
				id, err = strconv.Atoi(condition)
				if err != nil || id < 1 {
					return atom{}, false, p.err("invalid group reference %q", condition)
				}
			}
			if p.lookbehind >= 0 && (id >= p.lookbehind || id >= len(p.groups) || !p.groups[id].closed) {
				return atom{}, false, p.err("invalid group reference in lookbehind")
			}
			p.conditions = append(p.conditions, id)
			a.kind, a.capture = conditional, id
		default:
			if c < 0 {
				return atom{}, false, p.err("unexpected end of pattern")
			}
			p.pos--
			newFlags, global, err := p.mode(fl, root)
			if err != nil {
				return atom{}, false, err
			}
			if global {
				p.global = newFlags
				return atom{}, true, nil
			}
			fl = newFlags
		}
	}
	firstCapture := len(p.groups)
	if capturing {
		a.capture = len(p.groups)
		p.groups = append(p.groups, captureInfo{})
		if name != "" {
			p.names[name] = a.capture
		}
	}
	outerLookbehind := p.lookbehind
	if a.kind == look && a.behind >= 0 && p.lookbehind < 0 {
		p.lookbehind = len(p.groups)
	}
	body, err := p.expression(fl, false)
	p.lookbehind = outerLookbehind
	if err != nil {
		return atom{}, false, err
	}
	if !p.eat(')') {
		return atom{}, false, p.err("missing ), unterminated subpattern")
	}
	if a.kind == conditional && len(body) > 2 {
		return atom{}, false, p.err("conditional backref with more than two branches")
	}
	if a.kind == conditional && len(body) == 1 {
		body = append(body, nil)
	}
	a.body, a.width = body, expressionWidth(body)
	a.writesCapture = len(p.groups) != firstCapture
	if a.kind == look {
		if a.behind >= 0 {
			if a.width.min != a.width.max || a.width.max == unbounded {
				return atom{}, false, p.err("look-behind requires fixed-width pattern")
			}
			a.behind = a.width.min
		}
		a.width = width{}
	}
	if capturing {
		p.groups[a.capture] = captureInfo{closed: true, width: a.width}
	}
	return a, false, nil
}

func (p *parser) until(end rune) (string, error) {
	start := p.pos
	for p.more() && p.peek() != end {
		p.pos++
	}
	if !p.eat(end) {
		return "", p.err("missing %c", end)
	}
	return string(p.source[start : p.pos-1]), nil
}
func (p *parser) identifier(end rune) (string, error) {
	name, err := p.until(end)
	if err != nil {
		return "", err
	}
	if !isIdentifier(name) {
		return "", p.err("bad character in group name %q", name)
	}
	return name, nil
}
func (p *parser) backreference(id int) error {
	if id < 1 || id >= len(p.groups) {
		return p.err("invalid group reference %d", id)
	}
	if !p.groups[id].closed {
		return p.err("cannot refer to an open group")
	}
	if p.lookbehind >= 0 && id >= p.lookbehind {
		return p.err("cannot refer to group defined in the same lookbehind")
	}
	return nil
}

func (p *parser) mode(fl flags, root bool) (flags, bool, error) {
	var add, remove flags
	var kind rune
	off := false
	start := p.pos
	for {
		var f flags
		switch c := p.take(); c {
		case 'i':
			f = ignoreCase
		case 'm':
			f = multiline
		case 's':
			f = dotAll
		case 'x':
			f = verbose
		case 'a', 'u':
			if off || kind != 0 && kind != c {
				return 0, false, p.err("incompatible type flags")
			}
			kind = c
			continue
		case '-':
			if off {
				return 0, false, p.err("missing flag")
			}
			off = true
			continue
		case ':', ')':
			global := c == ')'
			if p.pos == start+1 || off && remove == 0 || add&remove != 0 || global && (!root || off) {
				return 0, false, p.err("invalid inline flags")
			}
			if global && kind == 'u' && fl&ascii != 0 || global && kind == 'a' && p.globalUnicode {
				return 0, false, p.err("incompatible type flags")
			}
			if kind == 'a' {
				fl |= ascii
			}
			if kind == 'u' {
				fl &^= ascii
				if global {
					p.globalUnicode = true
				}
			}
			return (fl | add) &^ remove, global, nil
		default:
			return 0, false, p.err("unknown extension or inline flag")
		}
		if off {
			remove |= f
		} else {
			add |= f
		}
	}
}

func (p *parser) quantifier() (int, int, bool, error) {
	switch p.peek() {
	case '*':
		p.pos++
		return 0, unbounded, true, nil
	case '+':
		p.pos++
		return 1, unbounded, true, nil
	case '?':
		p.pos++
		return 0, 1, true, nil
	case '{':
		start := p.pos
		p.pos++
		lo, startLo := p.count()
		hi := lo
		if p.eat(',') {
			var found bool
			hi, found = p.count()
			if !found {
				hi = unbounded
			}
		} else if !startLo {
			p.pos = start
			return 0, 0, false, nil
		}
		if !p.eat('}') {
			p.pos = start
			return 0, 0, false, nil
		}
		if lo > hi {
			return 0, 0, false, p.err("min repeat greater than max repeat")
		}
		if lo >= math.MaxUint32 || hi != unbounded && hi >= math.MaxUint32 {
			return 0, 0, false, p.err("repetition number too large")
		}
		return lo, hi, true, nil
	}
	return 0, 0, false, nil
}
func (p *parser) count() (int, bool) {
	start := p.pos
	for decimal(p.peek()) {
		p.pos++
	}
	if start == p.pos {
		return 0, false
	}
	n, err := strconv.ParseUint(string(p.source[start:p.pos]), 10, 32)
	if err != nil {
		return math.MaxUint32, true
	}
	return int(n), true
}
func decimal(c rune) bool { return c >= '0' && c <= '9' }

func expressionWidth(expr expression) width {
	result := width{unbounded, 0}
	for _, seq := range expr {
		var total width
		for _, item := range seq {
			total.min = widthAdd(total.min, widthMul(item.atom.width.min, item.min))
			total.max = widthAdd(total.max, widthMul(item.atom.width.max, item.max))
		}
		result = width{min(result.min, total.min), max(result.max, total.max)}
	}
	return result
}
func widthAdd(a, b int) int {
	if unbounded-a < b {
		return unbounded
	}
	return a + b
}
func widthMul(a, b int) int {
	if a > 0 && unbounded/a < b {
		return unbounded
	}
	return a * b
}
