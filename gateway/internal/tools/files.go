package tools

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"time"
	"unicode/utf8"
)

func resolvePath(cwd, path string) string {
	if filepath.IsAbs(path) {
		return path
	}
	if cwd != "" {
		return pathSpelling(cwd + "/" + path)
	}
	if abs, err := filepath.Abs(path); err == nil {
		return abs
	}
	return path
}

// pathSpelling collapses redundant separators and '.' without changing the
// resolution of '..' following a symbolic link.
func pathSpelling(path string) string {
	prefix := ""
	if strings.HasPrefix(path, "/") {
		prefix = "/"
	}
	if strings.HasPrefix(path, "//") && !strings.HasPrefix(path, "///") {
		prefix = "//"
	}
	parts := strings.FieldsFunc(path, func(c rune) bool { return c == '/' })
	kept := parts[:0]
	for _, part := range parts {
		if part != "." {
			kept = append(kept, part)
		}
	}
	result := prefix + strings.Join(kept, "/")
	if result == "" {
		return "."
	}
	return result
}

func fileReason(err error) string {
	switch {
	case errors.Is(err, fs.ErrNotExist):
		return "No such file"
	case errors.Is(err, fs.ErrPermission):
		return "Permission denied"
	case errors.Is(err, syscall.EISDIR):
		return "Is a directory"
	case errors.Is(err, syscall.ENOTDIR):
		return "Not a directory"
	}
	var errno syscall.Errno
	if errors.As(err, &errno) {
		return errno.Error()
	}
	return err.Error()
}

func universalNewlines(text string) string {
	return strings.ReplaceAll(strings.ReplaceAll(text, "\r\n", "\n"), "\r", "\n")
}

func readText(ctx context.Context, path string) (string, error) {
	raw, err := readBytes(ctx, path, -1)
	if err != nil {
		return "", err
	}
	if !utf8.Valid(raw) {
		return "", errors.New("file is not valid UTF-8")
	}
	return universalNewlines(string(raw)), nil
}

func readBytes(ctx context.Context, path string, limit int64) ([]byte, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NONBLOCK, 0)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	var reader io.Reader = contextReader{ctx: ctx, reader: file}
	if stat, err := file.Stat(); err == nil && stat.Mode()&os.ModeNamedPipe != 0 {
		conn, err := file.SyscallConn()
		if err != nil {
			return nil, err
		}
		reader = fifoReader{ctx: ctx, conn: conn}
	}
	if limit >= 0 {
		reader = io.LimitReader(reader, limit)
	}
	return io.ReadAll(reader)
}

type contextReader struct {
	ctx    context.Context
	reader io.Reader
}

func (r contextReader) Read(buf []byte) (int, error) {
	if err := r.ctx.Err(); err != nil {
		return 0, err
	}
	return r.reader.Read(buf)
}

type fifoReader struct {
	ctx  context.Context
	conn syscall.RawConn
}

func (r fifoReader) Read(p []byte) (int, error) {
	for {
		if err := r.ctx.Err(); err != nil {
			return 0, err
		}
		var ready bool
		var n int
		var readErr error
		if err := r.conn.Control(func(fd uintptr) {
			ready, readErr = fifoReadable(fd)
			if ready && readErr == nil {
				n, readErr = syscall.Read(int(fd), p)
			}
		}); err != nil {
			return 0, err
		}
		if readErr == syscall.EAGAIN || readErr == syscall.EINTR {
			continue
		}
		if readErr != nil {
			return 0, readErr
		}
		if ready {
			if n == 0 {
				return 0, io.EOF
			}
			return n, nil
		}
	}
}

func waitFIFO(ctx context.Context) error {
	timer := time.NewTimer(15 * time.Millisecond)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-timer.C:
		return nil
	}
}

// lockFiles serializes read-modify-replace across paths, including names
// equivalent on case-insensitive filesystems and paths created concurrently.
// Special files release the slot before waiting for their peer.
func (s *builtinState) lockFiles(ctx context.Context) (func(), error) {
	select {
	case s.fileSlot <- struct{}{}:
		return func() { <-s.fileSlot }, nil
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

// writePath follows a final symlink, including when its target does not yet
// exist. The caller can distinguish this case from ordinary parent creation.
func writePath(path string) (string, bool, error) {
	path = pathSpelling(path)
	linked := false
	for range 40 {
		link, err := os.Readlink(path)
		if errors.Is(err, syscall.EINVAL) || errors.Is(err, fs.ErrNotExist) {
			if linked {
				if _, err := os.Stat(parentPath(path)); err != nil {
					return "", linked, err
				}
			}
			return path, linked, nil
		}
		if err != nil {
			return "", linked, err
		}
		linked = true
		if filepath.IsAbs(link) {
			path = pathSpelling(link)
		} else {
			path = pathSpelling(parentPath(path) + "/" + link)
		}
	}
	return "", linked, syscall.ELOOP
}

func parentPath(path string) string {
	parent, _ := filepath.Split(path)
	if parent == "" {
		return "."
	}
	return pathSpelling(parent)
}

// resolvedWriteParent pins the checked parent spelling across a file operation.
// Missing ancestors are left for the normal creation path.
func resolvedWriteParent(path string) string {
	if real, err := filepath.EvalSymlinks(parentPath(path)); err == nil {
		return filepath.Join(real, filepath.Base(path))
	}
	return path
}

func replaceText(ctx context.Context, target, content string, info fs.FileInfo, linked bool) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if info != nil {
		if info.IsDir() {
			return syscall.EISDIR
		}
		if !info.Mode().IsRegular() {
			return writeSpecial(ctx, target, content)
		}
		if err := syscall.Access(target, 2); err != nil {
			return err
		} // W_OK
	}
	parent := parentPath(target)
	if !linked {
		if err := os.MkdirAll(parent, 0o777); err != nil {
			if errors.Is(err, fs.ErrExist) {
				return syscall.ENOTDIR
			}
			return err
		}
	}
	var suffix [12]byte
	_, _ = rand.Read(suffix[:])
	tmp := parent + "/" + filepath.Base(target) + ".tmp." + hex.EncodeToString(suffix[:])
	mode := fs.FileMode(0o666)
	if info != nil {
		mode = 0o600
	}
	f, err := os.OpenFile(tmp, os.O_WRONLY|os.O_CREATE|os.O_EXCL, mode)
	if err != nil {
		return err
	}
	defer os.Remove(tmp)
	defer f.Close()
	if _, err := f.WriteString(content); err != nil {
		return err
	}
	if info != nil {
		if err := f.Chmod(info.Mode() & (fs.ModePerm | fs.ModeSetuid | fs.ModeSetgid | fs.ModeSticky)); err != nil {
			return err
		}
	}
	if err := f.Sync(); err != nil {
		return err
	}
	if err := f.Close(); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	return os.Rename(tmp, target)
}

func writeSpecial(ctx context.Context, target, content string) error {
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		file, err := os.OpenFile(target, os.O_WRONLY|os.O_TRUNC|syscall.O_NONBLOCK, 0)
		if errors.Is(err, syscall.ENXIO) {
			if info, statErr := os.Stat(target); statErr == nil && info.Mode()&fs.ModeNamedPipe != 0 {
				if err := waitFIFO(ctx); err != nil {
					return err
				}
				continue
			}
		}
		if err != nil {
			return err
		}
		stop := context.AfterFunc(ctx, func() { _ = file.Close() })
		_, err = file.WriteString(content)
		stop()
		closeErr := file.Close()
		if err != nil {
			return err
		}
		return closeErr
	}
}
