// Package workspace provides read-only access to the gateway host's filesystem.
package workspace

import (
	"cmp"
	"container/heap"
	"context"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"math"
	"mime"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"
	"unicode/utf8"

	"golang.org/x/sys/unix"
	"golang.org/x/text/cases"
)

const DefaultListLimit = 200
const MaxListLimit = 1000

type Entry struct {
	Name          string  `json:"name"`
	Path          string  `json:"path"`
	Type          string  `json:"type"`
	Size          *int64  `json:"size"`
	MTime         float64 `json:"mtime"`
	MIME          *string `json:"mime"`
	SymlinkTarget *string `json:"symlink_target"`
	Broken        bool    `json:"broken"`
}

type Root struct {
	Path string `json:"path"`
	Kind string `json:"kind"`
	Name string `json:"name"`
}

type Listing struct {
	Path       string  `json:"path"`
	Entries    []Entry `json:"entries"`
	Total      int     `json:"total"`
	NextOffset *int    `json:"next_offset"`
}

type ErrorKind int

const (
	InvalidPath ErrorKind = iota + 1
	MissingEntry
	PermissionDenied
	InvalidPagination
)

type Error struct {
	Kind   ErrorKind
	Detail string
}

func (e *Error) Error() string { return e.Detail }

func Roots() []Root {
	home, _ := os.UserHomeDir()
	cwd, _ := os.Getwd()
	result := make([]Root, 0, 2)
	for _, root := range []Root{{Path: home, Kind: "home"}, {Path: cwd, Kind: "cwd"}} {
		if root.Path == "" || root.Path == "/" || strings.HasPrefix(root.Path, "~") || !utf8.ValidString(root.Path) {
			continue
		}
		path, err := filepath.Abs(root.Path)
		if err != nil || (len(result) == 1 && result[0].Path == path) {
			continue
		}
		if info, err := os.Stat(path); err == nil && info.IsDir() {
			result = append(result, Root{path, root.Kind, fileName(path)})
		}
	}
	return result
}

func normalize(raw string) (string, error) {
	if strings.ContainsRune(raw, 0) {
		return "", &Error{InvalidPath, "path contains a NUL byte"}
	}
	if !utf8.ValidString(raw) {
		return "", &Error{InvalidPath, "path must be UTF-8 encodable"}
	}
	if !filepath.IsAbs(raw) {
		return "", &Error{InvalidPath, fmt.Sprintf("path must be absolute: %q", raw)}
	}
	path := filepath.Clean(raw)
	if strings.HasPrefix(raw, "//") && !strings.HasPrefix(raw, "///") {
		path = "/" + path
	}
	return path, nil
}

func fileName(path string) string {
	if path == "//" {
		return path
	}
	return filepath.Base(path)
}

func classify(err error, path, absent, fallback string) error {
	switch {
	case errors.Is(err, fs.ErrNotExist):
		return &Error{MissingEntry, absent + ": " + path}
	case errors.Is(err, fs.ErrPermission):
		return &Error{PermissionDenied, "permission denied: " + path}
	default:
		return &Error{InvalidPath, fallback + ": " + path}
	}
}

func mimeType(name string) string {
	ext := strings.ToLower(filepath.Ext(name))
	switch ext {
	case ".gz", ".bz2", ".xz", ".z":
		ext = strings.ToLower(filepath.Ext(strings.TrimSuffix(name, filepath.Ext(name))))
	case ".tgz", ".tbz2", ".txz":
		ext = ".tar"
	case ".svgz":
		ext = ".svg"
	}
	switch ext {
	case ".md", ".markdown":
		return "text/markdown"
	case ".bin":
		return "application/octet-stream"
	case ".xml":
		return "application/xml"
	}
	value, _, _ := strings.Cut(mime.TypeByExtension(ext), ";")
	return value
}

func epoch(t time.Time) float64 {
	return float64(t.Unix()) + float64(t.Nanosecond())/1e9
}

func describe(name, path string, info fs.FileInfo) Entry {
	entry := Entry{Name: name, Path: path, MTime: epoch(info.ModTime())}
	switch mode := info.Mode(); {
	case mode&fs.ModeSymlink != 0:
		entry.Type = "symlink"
		if target, err := os.Readlink(path); err == nil && utf8.ValidString(target) {
			entry.SymlinkTarget = &target
		}
		_, err := os.Stat(path)
		entry.Broken = err != nil
	case mode.IsDir():
		entry.Type = "dir"
	case mode.IsRegular():
		entry.Type = "file"
		size := info.Size()
		entry.Size = &size
		if mime := mimeType(name); mime != "" {
			entry.MIME = &mime
		}
	default:
		entry.Type = "other"
	}
	return entry
}

func Stat(raw string) (Entry, error) {
	path, err := normalize(raw)
	if err != nil {
		return Entry{}, err
	}
	info, err := os.Lstat(path)
	if err != nil {
		return Entry{}, classify(err, path, "no such entry", "cannot stat")
	}
	return describe(fileName(path), path, info), nil
}

type candidate struct {
	name, fold string
	kind       int
	info       fs.FileInfo
}

func compareCandidates(a, b candidate) int {
	return cmp.Or(cmp.Compare(a.kind, b.kind), cmp.Compare(a.fold, b.fold), cmp.Compare(a.name, b.name))
}

type candidateHeap []candidate

func (h candidateHeap) Len() int           { return len(h) }
func (h candidateHeap) Less(i, j int) bool { return compareCandidates(h[i], h[j]) > 0 }
func (h candidateHeap) Swap(i, j int)      { h[i], h[j] = h[j], h[i] }
func (h *candidateHeap) Push(value any)    { *h = append(*h, value.(candidate)) }
func (h *candidateHeap) Pop() any {
	last := len(*h) - 1
	item := (*h)[last]
	(*h)[last] = candidate{}
	*h = (*h)[:last]
	return item
}

func List(ctx context.Context, raw string, offset, limit int) (Listing, error) {
	if offset < 0 || limit < 1 || limit > MaxListLimit {
		return Listing{}, &Error{InvalidPagination, "invalid workspace offset or limit"}
	}
	path, err := normalize(raw)
	if err != nil {
		return Listing{}, err
	}
	dir, err := os.OpenFile(path, os.O_RDONLY|unix.O_DIRECTORY, 0)
	if errors.Is(err, unix.ENOTDIR) {
		return Listing{}, &Error{InvalidPath, "not a directory: " + path}
	}
	if err != nil {
		return Listing{}, classify(err, path, "directory not found", "cannot list directory")
	}
	defer dir.Close()
	prefix := path
	if !strings.HasSuffix(prefix, "/") {
		prefix += "/"
	}
	fold := cases.Fold()
	pageEnd := min(offset, math.MaxInt-limit) + limit
	var entries candidateHeap
	total := 0
	for {
		if err := ctx.Err(); err != nil {
			return Listing{}, err
		}
		names, err := dir.Readdirnames(128)
		if err != nil && !errors.Is(err, io.EOF) {
			return Listing{}, classify(err, path, "directory not found", "cannot list directory")
		}
		for _, name := range names {
			if !utf8.ValidString(name) {
				continue
			}
			info, err := os.Lstat(prefix + name)
			if err != nil {
				continue
			}
			total++
			item := candidate{name: name, fold: fold.String(name), kind: 1, info: info}
			if info.IsDir() {
				item.kind = 0
			}
			if len(entries) < pageEnd {
				heap.Push(&entries, item)
			} else if compareCandidates(item, entries[0]) < 0 {
				entries[0] = item
				heap.Fix(&entries, 0)
			}
		}
		if errors.Is(err, io.EOF) {
			break
		}
	}
	slices.SortFunc(entries, compareCandidates)
	start := min(offset, total)
	result := Listing{Path: path, Entries: make([]Entry, 0, len(entries)-start), Total: total}
	for _, item := range entries[start:] {
		result.Entries = append(result.Entries, describe(item.name, prefix+item.name, item.info))
	}
	if pageEnd < total {
		result.NextOffset = &pageEnd
	}
	return result, nil
}

type ReadFile struct {
	*os.File
	Name string
	MIME string
	Info fs.FileInfo
}

// OpenRead checks and returns the same nonblocking file descriptor used to
// stream the response. A concurrently replaced path cannot change its type.
func OpenRead(raw string) (*ReadFile, error) {
	path, err := normalize(raw)
	if err != nil {
		return nil, err
	}
	file, err := os.OpenFile(path, os.O_RDONLY|unix.O_NONBLOCK, 0)
	if err != nil {
		return nil, classify(err, path, "no such entry", "cannot read")
	}
	info, err := file.Stat()
	if err == nil && info.Mode().IsRegular() {
		name := fileName(path)
		return &ReadFile{file, name, mimeType(name), info}, nil
	}
	file.Close()
	if err != nil {
		return nil, classify(err, path, "no such entry", "cannot read")
	}
	if info.IsDir() {
		return nil, &Error{InvalidPath, "is a directory: " + path}
	}
	return nil, &Error{InvalidPath, "not a regular file: " + path}
}
