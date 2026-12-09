// Package pyregex implements Python 3.12 string-pattern search for Bash rules.
package pyregex

import (
	"context"
	"errors"
	"regexp"
	"strings"
	"time"
)

// MatchTimeout bounds the work of a Bash rules evaluation independently of the
// shell process budget, which begins only after permission is established.
const MatchTimeout = 250 * time.Millisecond

//lint:ignore ST1005 Python is a proper noun.
var ErrMatchTimeout = errors.New("Python regex search timed out")

// Regexp is an immutable compiled Python string pattern.
type Regexp struct {
	expr   expression
	groups int
	fast   *regexp.Regexp
}

// Compile validates Python syntax before selecting an implementation.
func Compile(pattern string) (*Regexp, error) {
	p := parser{source: []rune(pattern), names: make(map[string]int), groups: []captureInfo{{}}, lookbehind: -1}
	expr, err := p.expression(0, true)
	if err != nil {
		return nil, err
	}
	if p.more() {
		return nil, p.err("unbalanced parenthesis")
	}
	for _, ref := range p.conditions {
		if ref >= len(p.groups) {
			return nil, p.err("invalid group reference %d", ref)
		}
	}
	r := &Regexp{expr: expr, groups: len(p.groups)}
	if pattern, ok := re2Expression(expr); ok {
		r.fast, _ = regexp.Compile(pattern)
	}
	return r, nil
}

// Search evaluates a pattern anywhere in text, with the same acceptance
// semantics as re.search. The caller can supply a shared deadline for a list.
func (r *Regexp) Search(ctx context.Context, text string) (bool, error) {
	if err := ctx.Err(); err != nil {
		return false, err
	}
	if r.fast != nil && !strings.HasSuffix(text, "\n") {
		matched := r.fast.MatchString(text)
		return matched, ctx.Err()
	}
	m := matcher{ctx: ctx, text: []rune(text), captures: make([]span, r.groups), deadline: time.Now().Add(MatchTimeout)}
	for start := 0; start <= len(m.text); start++ {
		if m.expression(r.expr, start, accept) {
			return true, ctx.Err()
		}
		if m.err != nil {
			return false, m.err
		}
	}
	return false, ctx.Err()
}
