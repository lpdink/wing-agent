package settings

import (
	"fmt"
	"os"
	"path/filepath"
	"slices"

	"github.com/lpdink/wing-agent/gateway/internal/settings/resourcepath"
)

// InspectHooks resolves configured Hook paths and reports unsupported Python files.
// Empty matches are informational and named home expansion failures are returned.
func InspectHooks(cwd string, patterns []string) (HookDiagnostics, error) {
	var result HookDiagnostics
	for _, pattern := range patterns {
		paths, err := resourcepath.Match(cwd, pattern, false)
		if err != nil {
			return result, err
		}
		if len(paths) == 0 {
			result.Unmatched = append(result.Unmatched, pattern)
		}
		slices.Sort(paths)
		for _, path := range paths {
			if filepath.Ext(path) != ".py" || filepath.Base(path) == ".py" {
				continue
			}
			if info, err := os.Stat(path); err == nil && info.Mode().IsRegular() {
				result.PythonFiles = append(result.PythonFiles, path)
			}
		}
	}
	return result, nil
}

type HookDiagnostics struct {
	PythonFiles []string
	Unmatched   []string
}

func (d HookDiagnostics) Messages() []string {
	messages := make([]string, 0, len(d.PythonFiles)+len(d.Unmatched))
	for _, path := range d.PythonFiles {
		messages = append(messages, fmt.Sprintf("Python Hook execution is unavailable: %s", path))
	}
	for _, pattern := range d.Unmatched {
		messages = append(messages, fmt.Sprintf("No hook files matched pattern: %s", pattern))
	}
	return messages
}
