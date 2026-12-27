package resourcepath

import (
	"os"
	"path/filepath"
	"slices"
	"testing"
)

func TestMatchUsesCurrentDirectoryAndLiteralGlobCharacters(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	for _, name := range []string{`team\].md`, `team\-.md`, `team\a.md`, `team].md`} {
		if err := os.WriteFile(name, nil, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	matches, err := Match("", `team\[]-].md`, false)
	if err != nil {
		t.Fatal(err)
	}
	slices.Sort(matches)
	want := []string{filepath.Join(dir, `team\-.md`), filepath.Join(dir, `team\].md`)}
	if !slices.Equal(matches, want) {
		t.Fatalf("paths = %q, want %q", matches, want)
	}
	t.Setenv("HOME", "")
	if matches, err := Match("", "~/team*.md", false); err == nil || len(matches) != 0 {
		t.Fatalf("missing home glob = %q, %v", matches, err)
	}
}
