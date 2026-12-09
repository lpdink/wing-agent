package pyregex

import (
	"context"
	"time"
)

type span struct {
	start, end int
	present    bool
}

type captureChange struct {
	id  int
	old span
}

type matcher struct {
	ctx      context.Context
	text     []rune
	captures []span
	changes  []captureChange
	deadline time.Time
	steps    uint64
	err      error
}

type continuation func(int) bool

func accept(int) bool { return true }

func (m *matcher) tick() bool {
	if m.err != nil {
		return false
	}
	m.steps++
	if m.steps%256 == 1 {
		if err := m.ctx.Err(); err != nil {
			m.err = err
		} else if !time.Now().Before(m.deadline) {
			m.err = ErrMatchTimeout
		}
	}
	return m.err == nil
}

func (m *matcher) restore(mark int) {
	for i := len(m.changes) - 1; i >= mark; i-- {
		change := m.changes[i]
		m.captures[change.id] = change.old
	}
	m.changes = m.changes[:mark]
}

func (m *matcher) expression(expr expression, pos int, next continuation) bool {
	for _, seq := range expr {
		if m.sequence(seq, pos, next) {
			return true
		}
		if m.err != nil {
			break
		}
	}
	return false
}

func (m *matcher) sequence(seq []piece, pos int, next continuation) bool {
	if !m.tick() {
		return false
	}
	if len(seq) == 0 {
		return next(pos)
	}
	item := seq[0]
	rest := func(end int) bool { return m.sequence(seq[1:], end, next) }
	if item.min == 1 && item.max == 1 && !item.possessive {
		return m.atom(item.atom, pos, rest)
	}
	if item.atom.kind == literal || item.atom.kind == characterSet || item.atom.kind == dot {
		return m.repeatCharacter(item, pos, rest)
	}
	// A zero-width expression with no capture writes sees identical input
	// and state on every repetition, regardless of the repeat count.
	if item.atom.width.max == 0 && !item.atom.writesCapture {
		if item.min == 0 {
			return rest(pos)
		}
		return m.atom(item.atom, pos, func(int) bool { return rest(pos) })
	}
	if item.possessive {
		mark := len(m.changes)
		end := pos
		if m.repeat(item, 0, pos, false, func(value int) bool { end = value; return true }) && rest(end) {
			return true
		}
		m.restore(mark)
		return false
	}
	return m.repeat(item, 0, pos, false, rest)
}

func (m *matcher) repeatCharacter(p piece, pos int, next continuation) bool {
	limit := min(len(m.text), pos+min(p.max, len(m.text)-pos))
	if p.min > limit-pos {
		return false
	}
	end := pos
	for p.lazy || end < limit {
		if !m.tick() {
			return false
		}
		if p.lazy && end-pos >= p.min && next(end) {
			return true
		}
		if end >= limit || !p.atom.matchesRune(m.text[end]) {
			break
		}
		end++
	}
	if p.lazy || end-pos < p.min {
		return false
	}
	if p.possessive {
		return next(end)
	}
	for at := end; at-pos >= p.min && m.tick(); at-- {
		if next(at) {
			return true
		}
	}
	return false
}

func (m *matcher) repeat(p piece, count, pos int, empty bool, next continuation) bool {
	if !m.tick() {
		return false
	}
	if p.atom.width.min > 0 && p.min-count > (len(m.text)-pos)/p.atom.width.min {
		return false
	}
	if p.lazy && count >= p.min && next(pos) {
		return true
	}
	if count < p.max && !empty {
		if m.atom(p.atom, pos, func(end int) bool {
			return m.repeat(p, count+1, end, end == pos && count+1 >= p.min, next)
		}) {
			return true
		}
	}
	return !p.lazy && count >= p.min && next(pos)
}

func (a atom) matchesRune(r rune) bool {
	switch a.kind {
	case literal:
		return sameLiteral(a.ch, r, a.fl)
	case characterSet:
		return inSet(a.set, r, a.fl) != a.negative
	case dot:
		return r != '\n' || a.fl&dotAll != 0
	default:
		return false
	}
}

func (m *matcher) atom(a atom, pos int, next continuation) bool {
	if !m.tick() {
		return false
	}
	switch a.kind {
	case literal, characterSet, dot:
		return pos < len(m.text) && a.matchesRune(m.text[pos]) && next(pos+1)
	case assertion:
		return m.at(a.ch, a.fl, pos) && next(pos)
	case reference:
		return m.ref(a, pos, next)
	case conditional:
		branch := 1
		if m.captures[a.capture].present {
			branch = 0
		}
		return m.sequence(a.body[branch], pos, next)
	case group:
		if a.atomic {
			return m.atomic(a.body, pos, next)
		}
		if a.capture == 0 {
			return m.expression(a.body, pos, next)
		}
		return m.expression(a.body, pos, func(end int) bool {
			mark := len(m.changes)
			m.changes = append(m.changes, captureChange{a.capture, m.captures[a.capture]})
			m.captures[a.capture] = span{pos, end, true}
			if next(end) {
				return true
			}
			m.restore(mark)
			return false
		})
	case look:
		start := pos
		condition := continuation(accept)
		if a.behind >= 0 {
			start -= a.behind
			condition = func(end int) bool { return end == pos }
		}
		mark := len(m.changes)
		matched := start >= 0 && m.expression(a.body, start, condition)
		if m.err == nil && matched != a.negative && next(pos) {
			return true
		}
		m.restore(mark)
	}
	return false
}

func (m *matcher) atomic(expr expression, pos int, next continuation) bool {
	mark := len(m.changes)
	end := pos
	if m.expression(expr, pos, func(value int) bool { end = value; return true }) && next(end) {
		return true
	}
	m.restore(mark)
	return false
}

func (m *matcher) ref(a atom, pos int, next continuation) bool {
	capture := m.captures[a.capture]
	if !capture.present || capture.end-capture.start > len(m.text)-pos {
		return false
	}
	for i := capture.start; i < capture.end; i++ {
		if !m.tick() {
			return false
		}
		left, right := m.text[i], m.text[pos]
		if left != right && (a.fl&ignoreCase == 0 || lower(left, a.fl) != lower(right, a.fl)) {
			return false
		}
		pos++
	}
	return next(pos)
}

func (m *matcher) at(ch rune, fl flags, pos int) bool {
	switch ch {
	case 'A':
		return pos == 0
	case 'Z':
		return pos == len(m.text)
	case '^':
		return pos == 0 || fl&multiline != 0 && m.text[pos-1] == '\n'
	case '$':
		return pos == len(m.text) || m.text[pos] == '\n' && (fl&multiline != 0 || pos == len(m.text)-1)
	case 'b', 'B':
		if len(m.text) == 0 {
			return false
		}
		left := pos > 0 && isWord(m.text[pos-1], fl)
		right := pos < len(m.text) && isWord(m.text[pos], fl)
		return (left != right) == (ch == 'b')
	}
	return false
}
