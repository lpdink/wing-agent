package settings

import (
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestHookPatternsReportFilesAndExpansionFailure(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	for _, name := range []string{"hooks/a.py", "hooks/z.py", "hooks/.hidden.py", "hooks/notes.txt", "hooks/nested/sub.py"} {
		writeFixture(t, filepath.Join(home, name), "raise RuntimeError('should not be executed')")
	}
	patterns := []string{"~/hooks/*.py", "~/hooks/**/*.py", "~/missing/*.py"}
	diagnostics, err := InspectHooks(home, patterns)
	if err != nil || !slices.Equal(diagnostics.PythonFiles, []string{
		filepath.Join(home, "hooks/a.py"), filepath.Join(home, "hooks/z.py"), filepath.Join(home, "hooks/nested/sub.py"),
	}) || !slices.Equal(diagnostics.Unmatched, []string{patterns[2]}) {
		t.Fatalf("diagnostics = %+v, %v", diagnostics, err)
	}
	if messages := diagnostics.Messages(); len(messages) != 4 || !strings.Contains(messages[0], "Python Hook execution is unavailable") {
		t.Fatalf("messages = %v", messages)
	}
	if _, err := InspectHooks(home, []string{"~wing-test-absent-user-103957/hook.py"}); err == nil {
		t.Fatal("unknown user should fail Hook path resolution")
	}
}

func TestHookCharacterClassesAndDotfileSuffix(t *testing.T) {
	cwd := t.TempDir()
	for _, name := range []string{"-.py", "a.py", "b.py", "c.py", ".py", ".hidden.py"} {
		writeFixture(t, filepath.Join(cwd, name), "# inert")
	}
	for pattern, names := range map[string][]string{
		"[a-].py":  {"-.py", "a.py"},
		"[-a].py":  {"-.py", "a.py"},
		"[a-c].py": {"a.py", "b.py", "c.py"},
		"[!a-].py": {"b.py", "c.py"},
		".py":      {},
		".*.py":    {".hidden.py"},
	} {
		t.Run(pattern, func(t *testing.T) {
			hooks, err := InspectHooks(cwd, []string{pattern})
			for i, path := range hooks.PythonFiles {
				hooks.PythonFiles[i] = filepath.Base(path)
			}
			if err != nil || !slices.Equal(hooks.PythonFiles, names) || len(hooks.Unmatched) != 0 {
				t.Fatalf("pattern matches = %+v, %v", hooks, err)
			}
		})
	}
}
