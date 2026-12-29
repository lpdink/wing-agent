package storage

import (
	"bytes"
	"crypto/rand"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"log/slog"
	"os"
	"syscall"
)

const (
	mediaDir = "media"
	filesDir = "files"
)

// FileRef identifies a stored upload. Path is empty for memory storage.
type FileRef struct {
	Name  string
	Path  string
	Bytes int
}

func mediaPath(root, sessionID, mediaID string) (string, error) {
	if err := ValidateSessionID(sessionID); err != nil {
		return "", err
	}
	if err := ValidateMediaID(mediaID); err != nil {
		return "", err
	}
	return pathIn(pathIn(pathIn(root, sessionID), mediaDir), mediaID), nil
}

func checkMediaContent(id string, data []byte) error {
	if actual := fmt.Sprintf("%x", sha256.Sum256(data)); actual != id {
		return fmt.Errorf("media content-address mismatch: id=%s sha256=%s", id, actual)
	}
	return nil
}

func (s *FileStore) WriteMedia(id, mediaID string, data []byte) error {
	path, err := mediaPath(s.root, id, mediaID)
	if err != nil {
		return err
	}
	directory, err := realDirectory(pathIn(s.root, id))
	if err != nil {
		return err
	}
	if directory {
		directory, err = realDirectory(pathIn(pathIn(s.root, id), mediaDir))
		if err != nil {
			return err
		}
	}
	var info fs.FileInfo
	if directory {
		info, err = os.Lstat(path)
		if err != nil && !errors.Is(err, fs.ErrNotExist) {
			return err
		}
	}
	if info == nil {
		if err := checkMediaContent(mediaID, data); err != nil {
			return err
		}
	}
	id, unlock, err := s.lockSession(id, true, true)
	if err != nil {
		return err
	}
	defer unlock()
	path, _ = mediaPath(s.root, id, mediaID)
	dir := pathIn(pathIn(s.root, id), mediaDir)
	if err := mkdirDirectory(dir); err != nil {
		// A non-directory occupying this component must still report ENOTDIR.
		if errors.Is(err, fs.ErrExist) {
			return &os.PathError{Op: "mkdir", Path: dir, Err: syscall.ENOTDIR}
		}
		return err
	}
	current, err := os.Lstat(path)
	if err == nil {
		if !current.Mode().IsRegular() {
			return fmt.Errorf("media path %q is not a regular file", path)
		}
		return verifyStoredMedia(path, mediaID, int64(len(data)))
	}
	if !errors.Is(err, fs.ErrNotExist) {
		return err
	}
	if info != nil {
		if err := checkMediaContent(mediaID, data); err != nil {
			return err
		}
	}
	return atomicWrite(path, data)
}

// Reuse only a readable object that still matches its content address. Never
// repair a damaged object in place: other history records may reference it.
func verifyStoredMedia(path, id string, size int64) error {
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		return err
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		return err
	}
	if !info.Mode().IsRegular() || info.Size() != size {
		return errors.New("invalid stored media object")
	}
	hash := sha256.New()
	if _, err := io.CopyN(hash, file, size); err != nil {
		return err
	}
	if fmt.Sprintf("%x", hash.Sum(nil)) != id {
		return errors.New("stored media content-address mismatch")
	}
	return nil
}

func (s *FileStore) ReadMedia(id, mediaID string) ([]byte, error) {
	path, err := mediaPath(s.root, id, mediaID)
	if err != nil {
		return nil, err
	}
	directory, err := realDirectory(pathIn(s.root, id))
	if err == nil && !directory {
		return nil, nil
	}
	var info fs.FileInfo
	if err == nil {
		info, err = stat(path)
	}
	if err == nil && (info == nil || !info.Mode().IsRegular()) {
		return nil, nil
	}
	if err == nil {
		var data []byte
		data, err = os.ReadFile(path)
		if err == nil {
			return data, nil
		}
	}
	if !errors.Is(err, fs.ErrNotExist) {
		slog.Warn("Could not read session media", "path", path, "error", err)
	}
	return nil, nil
}

func (s *FileStore) MediaExists(id, mediaID string) (bool, error) {
	path, err := s.MediaPath(id, mediaID)
	return path != "", err
}

func (s *FileStore) MediaPath(id, mediaID string) (string, error) {
	path, err := mediaPath(s.root, id, mediaID)
	if err != nil {
		return "", err
	}
	directory, err := realDirectory(pathIn(s.root, id))
	if err != nil || !directory {
		return "", err
	}
	info, err := stat(path)
	if err != nil || info == nil || !info.Mode().IsRegular() {
		return "", err
	}
	return path, nil
}

func (s *FileStore) WriteFile(id, name string, data []byte) (FileRef, error) {
	if err := ValidateSessionID(id); err != nil {
		return FileRef{}, err
	}
	if err := ValidateFileName(name); err != nil {
		return FileRef{}, err
	}
	id, unlock, err := s.lockSession(id, true, false)
	if err != nil {
		return FileRef{}, err
	}
	defer unlock()
	session := pathIn(s.root, id)
	info, err := os.Lstat(session)
	if errors.Is(err, fs.ErrNotExist) {
		return FileRef{}, fmt.Errorf("%w: %q", ErrSessionDirMissing, id)
	}
	if err != nil {
		return FileRef{}, err
	}
	if !info.IsDir() {
		return FileRef{}, fmt.Errorf("session directory %q: %w", id, fs.ErrExist)
	}
	dir := pathIn(session, filesDir)
	if err := mkdirDirectory(dir); err != nil {
		return FileRef{}, err
	}
	candidate := name
	for index := 2; ; index++ {
		path := pathIn(dir, candidate)
		info, err := os.Lstat(path)
		if errors.Is(err, fs.ErrNotExist) {
			if err := replaceFile(path, pathIn(dir, ".wing-"+rand.Text()), func(file *os.File) error {
				_, err := file.Write(data)
				return err
			}, (*os.File).Sync); err != nil {
				return FileRef{}, err
			}
			return uploadedFileRef(dir, candidate, len(data))
		}
		if err != nil {
			return FileRef{}, err
		}
		if info.Mode().IsRegular() && info.Size() == int64(len(data)) {
			existing, err := os.ReadFile(path)
			if err != nil {
				return FileRef{}, err
			}
			if bytes.Equal(existing, data) {
				return uploadedFileRef(dir, candidate, len(data))
			}
		}
		candidate, err = suffixedName(name, index)
		if err != nil {
			return FileRef{}, err
		}
	}
}

func uploadedFileRef(dir, candidate string, size int) (FileRef, error) {
	actual, err := diskName(dir, candidate, 0)
	if err != nil {
		return FileRef{}, err
	}
	if actual == "" {
		return FileRef{}, fmt.Errorf("could not resolve stored file name %q", candidate)
	}
	return FileRef{Name: actual, Path: pathIn(dir, actual), Bytes: size}, nil
}
