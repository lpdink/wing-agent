package resourcepath

import (
	"os"
	"path/filepath"
	"slices"
	"testing"
)

func TestCoverageResourceGlobsRespectDotfilesNegationAndCycles(t *testing.T) {
	root := t.TempDir()
	for _, name := range []string{"a.md", "b.md", "[unfinished.md", ".secret.md", "nested/c.md", "nested/.private.md", "nested/more/d.md"} {
		path := filepath.Join(root, name)
		if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte("fixture\n"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Symlink("..", filepath.Join(root, "nested", "loop")); err != nil {
		t.Fatal(err)
	}
	t.Setenv("HOME", root)
	for _, fixture := range []struct {
		pattern   string
		recursive bool
		want      []string
	}{
		{"./[!a].md", false, []string{"b.md"}},
		{"[unfinished*.md", false, []string{"[unfinished.md"}},
		{"~/.s*.md", false, []string{".secret.md"}},
		{"**/.*.md", false, []string{"nested/.private.md"}},
		{"**/d.md", true, []string{"nested/more/d.md"}},
		{"a.md/*.md", true, nil},
		{"./a.md", true, []string{"a.md"}},
	} {
		paths, err := Match(root, fixture.pattern, fixture.recursive)
		if err != nil {
			t.Fatal(err)
		}
		var matches []string
		for _, path := range paths {
			name, err := filepath.Rel(root, path)
			if err != nil {
				t.Fatal(err)
			}
			matches = append(matches, name)
		}
		if !slices.Equal(matches, fixture.want) {
			t.Errorf("glob %q, recursive=%t: got %q, want %q", fixture.pattern, fixture.recursive, matches, fixture.want)
		}
	}
	if home, err := ExpandUser("~"); err != nil || home != root {
		t.Fatalf("tilde home = %q, %v", home, err)
	}
	if path, err := ExpandUser("~wing_qa_nonexistent_user_d6d84df4/config"); err == nil || path != "" {
		t.Fatalf("unknown user expansion = %q, %v", path, err)
	}
}
