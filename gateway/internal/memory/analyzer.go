package memory

import (
	"encoding/hex"
	"maps"
	"regexp"
	"slices"
	"strings"
	"unicode"
	"unicode/utf8"

	"golang.org/x/text/cases"
)

var (
	han       = regexp.MustCompile(`[\x{3400}-\x{4dbf}\x{4e00}-\x{9fff}\x{f900}-\x{faff}\x{20000}-\x{2ee5f}\x{2f800}-\x{2fa1f}\x{30000}-\x{323af}]+`)
	symbol    = regexp.MustCompile(`(?:\.\.?/|/|--?)?\.?[\pL\pN_]+(?:(?:/\.?|[.-]|::)[\pL\pN_]+)*(?:\+\+|#)?`)
	component = regexp.MustCompile(`[\pL\pN]+`)
	fold      = cases.Fold()
)

type term struct {
	token      string
	start, end int
}
type atom struct {
	original   term
	words      []term
	punctuated bool
}

func (a atom) code() bool { return a.punctuated || len(a.words) > 1 }

func token(text string) string {
	text = fold.String(text)
	for _, r := range text {
		if !(r >= 'a' && r <= 'z' || r >= '0' && r <= '9') {
			return "u" + hex.EncodeToString([]byte(text))
		}
	}
	return "a" + text
}

func splitComponent(text string, base int) []term {
	start := 0
	var prev rune
	var words []term
	for i, r := range text {
		next, _ := utf8.DecodeRuneInString(text[i+utf8.RuneLen(r):])
		if i != 0 && (unicode.IsNumber(prev) != unicode.IsNumber(r) || unicode.IsUpper(r) &&
			(unicode.IsLower(prev) || unicode.IsUpper(prev) && unicode.IsLower(next))) {
			words = append(words, term{token(text[start:i]), base + start, base + i})
			start = i
		}
		prev = r
	}
	return append(words, term{token(text[start:]), base + start, base + len(text)})
}

func atoms(text string) []atom {
	var result []atom
	symbols := func(start, end int) {
		for _, span := range symbol.FindAllStringIndex(text[start:end], -1) {
			begin, end := start+span[0], start+span[1]
			var words []term
			for _, part := range component.FindAllStringIndex(text[begin:end], -1) {
				words = append(words, splitComponent(text[begin+part[0]:begin+part[1]], begin+part[0])...)
			}
			if len(words) == 0 {
				continue
			}
			a := atom{words: words, punctuated: text[begin:end] != component.FindString(text[begin:end])}
			a.original = words[0]
			if a.code() {
				a.original = term{token(text[begin:end]), begin, end}
			}
			result = append(result, a)
		}
	}
	start := 0
	for _, span := range han.FindAllStringIndex(text, -1) {
		symbols(start, span[0])
		prev := -1
		for i, r := range text[span[0]:span[1]] {
			at := span[0] + i
			if prev >= 0 {
				end := at + utf8.RuneLen(r)
				result = append(result, atom{words: []term{{token(text[prev:end]), prev, end}}})
			}
			prev = at
		}
		start = span[1]
	}
	symbols(start, len(text))
	return result
}

func indexText(summary *string, content string) (string, string) {
	var exact, words []string
	texts := []string{content}
	if summary != nil {
		texts = []string{*summary, content}
	}
	for _, text := range texts {
		for _, a := range atoms(text) {
			if a.original.token != "" {
				exact = append(exact, a.original.token)
			}
			if a.original.token == "" || a.code() {
				for _, word := range a.words {
					words = append(words, word.token)
				}
			}
		}
	}
	return strings.Join(exact, " "), strings.Join(words, " ")
}

type stage struct {
	expression   string
	exact, words map[string]bool
}

func matchStage(exact, words map[string]bool, op string) stage {
	var clauses []string
	for _, t := range slices.Sorted(maps.Keys(exact)) {
		clauses = append(clauses, `exact:"`+t+`"`)
	}
	for _, t := range slices.Sorted(maps.Keys(words)) {
		clauses = append(clauses, `"`+t+`"`)
	}
	return stage{strings.Join(clauses, op), exact, words}
}

func searchStages(text string) ([]stage, error) {
	parts := atoms(text)
	exact, words, ordinary := map[string]bool{}, map[string]bool{}, map[string]bool{}
	for _, a := range parts {
		if a.code() {
			exact[a.original.token] = true
		}
		for _, t := range a.words {
			words[t.token] = true
			if !a.code() {
				ordinary[t.token] = true
			}
		}
	}
	if len(words) == 0 || len(words)+len(exact) > 32 {
		return nil, invalid("Use a more specific search term or shorten the memory query.")
	}
	var stages []stage
	if len(exact) != 0 {
		stages = append(stages, matchStage(exact, ordinary, " AND "))
		a := parts[0]
		if len(parts) == 1 && a.punctuated && trimSpace(text) == text[a.original.start:a.original.end] {
			return stages, nil
		}
	}
	stages = append(stages, matchStage(nil, words, " AND "))
	if len(words) > 1 {
		stages = append(stages, matchStage(nil, words, " OR "))
	}
	return stages, nil
}

func traceExcerpt(content string, match *stage) string {
	if match == nil {
		body := []rune(strings.TrimLeftFunc(content, isSpace))
		return strings.TrimRightFunc(string(body[:min(len(body), SummaryLimit)]), isSpace)
	}
	var prefix string
	body := content
	if heading, rest, ok := strings.Cut(content, "\n"); ok {
		heading = trimSpace(heading)
		if heading != "" && utf8.RuneCountInString(heading) <= 64 && trimSpace(rest) != "" {
			prefix, body = heading+" · ", rest
		}
	}
	runes := []rune(body)
	budget := SummaryLimit - utf8.RuneCountInString(prefix)
	if len(runes) <= budget {
		return prefix + trimSpace(body)
	}
	anchor, longest := 0, 0
	for _, a := range atoms(body) {
		if match.exact[a.original.token] {
			anchor = a.original.start
			break
		}
		candidates := a.words
		if a.code() {
			candidates = append(candidates, a.original)
		}
		for _, t := range candidates {
			if size := utf8.RuneCountInString(body[t.start:t.end]); match.words[t.token] && size > longest {
				longest, anchor = size, t.start
			}
		}
	}
	start := min(max(0, utf8.RuneCountInString(body[:anchor])-budget/4), len(runes)-budget+1)
	if start > 0 {
		prefix += "…"
		budget--
	}
	end := start + budget
	suffix := ""
	if end < len(runes) {
		end--
		suffix = "…"
	}
	return prefix + trimSpace(string(runes[start:end])) + suffix
}
