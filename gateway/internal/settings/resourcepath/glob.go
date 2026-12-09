package resourcepath

import (
	"os"
	"path/filepath"
	"strings"
)

// Match expands a filesystem glob in directory iteration order. Recursive
// patterns treat a complete ** component as zero or more path components.
func Match(cwd, pattern string, recursive bool) ([]string, error) {
	pattern, err := ExpandUser(pattern)
	if err != nil {
		return nil, err
	}
	if cwd == "" {
		cwd, err = os.Getwd()
		if err != nil {
			return nil, err
		}
	}
	if filepath.IsAbs(pattern) {
		cwd = "/"
	}
	components := strings.FieldsFunc(pattern, func(r rune) bool { return r == '/' })
	walker := globWalker{recursive: recursive}
	walker.walk(cwd, components, nil)
	return walker.matches, nil
}

type globWalker struct {
	recursive bool
	matches   []string
}

func (w *globWalker) walk(base string, parts []string, ancestors []os.FileInfo) {
	if len(parts) == 0 {
		if _, err := os.Lstat(base); err == nil {
			w.matches = append(w.matches, base)
		}
		return
	}
	part, rest := parts[0], parts[1:]
	if part == "." {
		w.walk(base, rest, nil)
		return
	}
	if !strings.ContainsAny(part, "*?[") {
		w.walk(join(base, part), rest, nil)
		return
	}
	if w.recursive && part == "**" {
		w.walk(base, rest, nil)
		info, err := os.Stat(base)
		if err != nil || !info.IsDir() {
			return
		}
		for _, parent := range ancestors {
			if os.SameFile(parent, info) {
				return
			}
		}
		ancestors = append(ancestors, info)
		for _, name := range readNames(base) {
			if !strings.HasPrefix(name, ".") {
				w.walk(join(base, name), parts, ancestors)
			}
		}
		return
	}
	dot := strings.HasPrefix(part, ".")
	pattern := matchPattern(part)
	for _, name := range readNames(base) {
		if !dot && strings.HasPrefix(name, ".") {
			continue
		}
		if matches, _ := filepath.Match(pattern, name); matches {
			w.walk(join(base, name), rest, nil)
		}
	}
}

func join(dir, name string) string {
	if strings.HasSuffix(dir, "/") {
		return dir + name
	}
	return dir + "/" + name
}

func readNames(path string) []string {
	if info, err := os.Stat(path); err != nil || !info.IsDir() {
		return nil
	}
	dir, err := os.Open(path)
	if err != nil {
		return nil
	}
	defer dir.Close()
	names, _ := dir.Readdirnames(-1)
	return names
}

func matchPattern(part string) string {
	// filepath.Match uses a caret for negation and treats backslash as an escape.
	var result strings.Builder
	for index := 0; index < len(part); index++ {
		switch part[index] {
		case '\\':
			result.WriteString(`\\`)
		case '[':
			start := index + 1
			negated := start < len(part) && part[start] == '!'
			if negated {
				start++
			}
			end := start
			if end < len(part) && part[end] == ']' {
				end++
			}
			for end < len(part) && part[end] != ']' {
				end++
			}
			if end == len(part) {
				result.WriteString(`\[`)
				continue
			}
			result.WriteByte('[')
			if negated {
				result.WriteByte('^')
			}
			class := part[start:end]
			for offset, char := range class {
				if char == '\\' || char == ']' || char == '^' || (char == '-' && (offset == 0 || offset == len(class)-1)) {
					result.WriteByte('\\')
				}
				result.WriteRune(char)
			}
			result.WriteByte(']')
			index = end
		default:
			result.WriteByte(part[index])
		}
	}
	return result.String()
}
