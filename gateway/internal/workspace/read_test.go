package workspace

import (
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"golang.org/x/sys/unix"
)

func requireKind(t *testing.T, err error, kind ErrorKind) {
	t.Helper()
	var problem *Error
	if !errors.As(err, &problem) || problem.Kind != kind || problem.Error() == "" {
		t.Fatalf("expected workspace error %d, got %v", kind, err)
	}
}

func TestReadPinsTargetWhileLinkBecomesBroken(t *testing.T) {
	dir := t.TempDir()
	target, link := filepath.Join(dir, "source.bin"), filepath.Join(dir, "rule.md")
	if err := os.WriteFile(target, []byte("original"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("source.bin", link); err != nil {
		t.Fatal(err)
	}
	page, err := List(t.Context(), dir, 0, 2)
	if err != nil || page.Total != 2 || len(page.Entries) != 2 {
		t.Fatalf("list = %+v, %v", page, err)
	}
	alias, source := page.Entries[0], page.Entries[1]
	if alias.Type != "symlink" || alias.Broken || alias.SymlinkTarget == nil ||
		*alias.SymlinkTarget != "source.bin" || alias.Size != nil || source.MIME == nil ||
		*source.MIME != "application/octet-stream" {
		t.Fatalf("entries = %+v", page.Entries)
	}
	opened, err := OpenRead(link)
	if err != nil {
		t.Fatal(err)
	}
	defer opened.Close()
	if err := os.Remove(target); err != nil {
		t.Fatal(err)
	}
	broken, err := Stat(link)
	if err != nil || !broken.Broken || broken.Type != "symlink" || broken.SymlinkTarget == nil ||
		*broken.SymlinkTarget != "source.bin" {
		t.Fatalf("broken link = %+v, %v", broken, err)
	}
	_, err = OpenRead(link)
	requireKind(t, err, MissingEntry)
	_, err = Stat(target)
	requireKind(t, err, MissingEntry)
	if err := unix.Mkfifo(target, 0o600); err != nil {
		t.Fatal(err)
	}
	if replacement, err := Stat(target); err != nil || replacement.Type != "other" ||
		replacement.Size != nil {
		t.Fatalf("replacement = %+v, %v", replacement, err)
	}
	_, err = OpenRead(link)
	requireKind(t, err, InvalidPath)
	data, err := io.ReadAll(opened)
	if err != nil || string(data) != "original" || opened.Name != "rule.md" || opened.MIME != "text/markdown" ||
		opened.Info.Size() != int64(len(data)) {
		t.Fatalf("pinned read = %q, %+v, %v", data, opened, err)
	}
}

func TestWorkspaceRootsAndListingRecovery(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	t.Setenv("HOME", dir)
	if roots := Roots(); !slices.Equal(roots, []Root{{Path: dir, Kind: "home", Name: filepath.Base(dir)}}) {
		t.Fatalf("duplicate roots = %+v", roots)
	}
	t.Setenv("HOME", "/")
	if roots := Roots(); len(roots) != 1 || roots[0].Kind != "cwd" || roots[0].Path != dir {
		t.Fatalf("cwd roots = %+v", roots)
	}
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, err := List(ctx, dir, 0, 1); !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled list = %v", err)
	}
	_, err := List(t.Context(), dir, -1, 1)
	requireKind(t, err, InvalidPagination)
	bad := filepath.Join(dir, "\xff.md")
	_, err = Stat(bad)
	requireKind(t, err, InvalidPath)
	if !strings.Contains(err.Error(), "UTF-8") {
		t.Fatalf("invalid encoding = %v", err)
	}
	for _, name := range []string{"one.xml.gz", "two.md"} {
		if err := os.WriteFile(filepath.Join(dir, name), nil, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	// Only the directory-entry filter needs a filesystem that can store this name.
	if err := os.WriteFile(bad, nil, 0o600); err != nil {
		var pathErr *os.PathError
		if !errors.As(err, &pathErr) || pathErr.Op != "open" ||
			(!errors.Is(err, unix.EILSEQ) && !errors.Is(err, unix.EINVAL)) {
			t.Fatal(err)
		}
		t.Logf("filesystem rejected non-UTF-8 filename: %v", pathErr.Err)
	}
	page, err := List(t.Context(), "/"+dir+"/./", 0, 1)
	if err != nil || page.Path != "/"+dir || page.Total != 2 || len(page.Entries) != 1 || page.NextOffset == nil ||
		*page.NextOffset != 1 {
		t.Fatalf("recovered listing = %+v, %v", page, err)
	}
	entry := page.Entries[0]
	if entry.Path != page.Path+"/one.xml.gz" || entry.MIME == nil || *entry.MIME != "application/xml" {
		t.Fatalf("compressed entry = %+v", entry)
	}
	last, err := List(t.Context(), page.Path, *page.NextOffset, 1)
	if err != nil || last.Total != 2 || last.NextOffset != nil || len(last.Entries) != 1 ||
		last.Entries[0].Path != page.Path+"/two.md" {
		t.Fatalf("last page = %+v, %v", last, err)
	}
	_, err = List(t.Context(), entry.Path, 0, 1)
	requireKind(t, err, InvalidPath)
	_, err = List(t.Context(), dir+"/missing", 0, 1)
	requireKind(t, err, MissingEntry)
	_, err = List(t.Context(), strings.TrimPrefix(dir, "/"), 0, 1)
	requireKind(t, err, InvalidPath)
	_, err = OpenRead(dir + "\x00")
	requireKind(t, err, InvalidPath)
	_, err = OpenRead(dir)
	requireKind(t, err, InvalidPath)
}
