package storage

import (
	"compress/flate"
	"compress/gzip"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"log/slog"
	"os"
	"strings"
	"syscall"

	"golang.org/x/sys/unix"
)

const (
	ArchiveCompressLimit = 256
	archiveByteBudget    = 256 << 20
	archiveMinBytes      = 8 << 10
	historyGzip          = historyFile + ".gz"
	historyTemp          = historyFile + ".tmp"
	compressedSnapshot   = -1
)

var ErrArchiveCorrupt = errors.New("archive history is corrupt")

// ObserveArchiveCorruption installs the metric callback before the store serves requests.
func (s *FileStore) ObserveArchiveCorruption(report func()) {
	s.onArchiveCorrupt = report
}

func (s *FileStore) recordArchiveCorruption(err error) {
	if errors.Is(err, ErrArchiveCorrupt) && s.onArchiveCorrupt != nil {
		s.onArchiveCorrupt()
	}
}

// CompressArchived compacts one round of frozen histories. The existing archive
// lock protects staging and publication. Compression and validation use open fds.
func (s *FileStore) CompressArchived(ctx context.Context, limit int) (int, error) {
	if limit <= 0 || ctx.Err() != nil {
		return 0, ctx.Err()
	}
	root := pathIn(s.root, archiveDir)
	if exists, err := realDirectory(root); err != nil || !exists {
		return 0, err
	}
	ids, err := sessionDirs(root)
	if err != nil {
		return 0, err
	}
	count := 0
	var processed int64
	for _, id := range ids {
		if err := ctx.Err(); err != nil {
			return count, err
		}
		if count >= limit || processed >= archiveByteBudget {
			break
		}
		size, err := s.compressArchive(ctx, root, id)
		if err != nil && !errors.Is(err, fs.ErrNotExist) && ctx.Err() == nil {
			s.recordArchiveCorruption(err)
			slog.WarnContext(ctx, "Could not compress archived history", "session_id", id, "error", err)
		}
		if size != 0 {
			count++
			processed += size
		}
	}
	return count, ctx.Err()
}

func (*MemoryStore) CompressArchived(ctx context.Context, _ int) (int, error) {
	return 0, ctx.Err()
}

// The staged name is outside the movable session directory, so restore cannot carry it into live storage.
func archiveStage(root, id string) string { return pathIn(root, ".wing-compress-"+id) }

func (s *FileStore) compressArchive(ctx context.Context, root, id string) (int64, error) {
	dir := pathIn(root, id)
	revision, err := revisionAt(dir)
	if err != nil {
		return 0, err
	}
	plainPath := pathIn(dir, historyFile)
	plain, info, err := openRegularHistory(plainPath)
	if err != nil {
		return 0, err
	}
	defer plain.Close()
	plainRevision, err := openHistoryRevision(plain)
	if err != nil {
		return 0, err
	}
	gz := pathIn(dir, historyGzip)
	packed, _, err := openRegularHistory(gz)
	if err == nil {
		defer packed.Close()
		return 0, s.healCompressedPair(ctx, dir, revision, plain, plainRevision, packed)
	}
	if !errors.Is(err, fs.ErrNotExist) || info.Size() < archiveMinBytes {
		if errors.Is(err, fs.ErrNotExist) {
			err = nil
		}
		return 0, err
	}
	stage := archiveStage(root, id)
	temp, err := s.stageCompressed(stage, dir, revision)
	if err != nil || temp == nil {
		return 0, err
	}
	defer temp.Close()
	defer s.discardCompressedStage(stage, temp)
	writer := gzip.NewWriter(temp)
	n, err := io.Copy(writer, summaryReader{ctx, plain})
	if err := errors.Join(err, writer.Close()); err != nil {
		return 0, err
	}
	if err := temp.Chmod(info.Mode().Perm()); err != nil {
		return 0, err
	}
	if err := temp.Sync(); err != nil {
		return 0, err
	}
	if _, err := temp.Seek(0, io.SeekStart); err != nil {
		return 0, err
	}
	size, err := decompressHistory(io.Discard, summaryReader{ctx, temp})
	if err != nil {
		return 0, err
	}
	if size != n || size != info.Size() {
		return 0, fmt.Errorf("%w: read %d history bytes, restored %d, expected %d", ErrArchiveCorrupt, n, size, info.Size())
	}

	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	if err := ctx.Err(); err != nil {
		return 0, err
	}
	if current, err := revisionAt(dir); err != nil || current != revision {
		return 0, err
	}
	if current, err := revisionAt(plainPath); err != nil || current != plainRevision {
		return 0, err
	}
	if same, err := sameHistoryFile(stage, temp); err != nil || !same {
		return 0, err
	}
	if _, err := os.Lstat(gz); !errors.Is(err, fs.ErrNotExist) {
		return 0, err
	}
	if err := os.Rename(stage, gz); err != nil {
		return 0, err
	}
	if err := syncDirectory(dir); err != nil {
		return 0, err
	}
	if err := dropPlainHistory(dir); err != nil {
		return 0, err
	}
	return size, nil
}

func (s *FileStore) stageCompressed(stage, dir string, revision archiveRevision) (*os.File, error) {
	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	if current, err := revisionAt(dir); err != nil || current != revision {
		return nil, err
	}
	// Replacing the name leaves an earlier in-flight fd intact. Only the current name may publish.
	if err := unlinkIfPresent(stage); err != nil {
		return nil, err
	}
	return os.OpenFile(stage, os.O_CREATE|os.O_EXCL|os.O_RDWR, 0o600)
}

func (s *FileStore) discardCompressedStage(stage string, temp *os.File) {
	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	if same, _ := sameHistoryFile(stage, temp); same {
		if err := unlinkIfPresent(stage); err != nil {
			slog.Warn("Could not remove staged archive compression", "path", stage, "error", err)
		}
	}
}

func (s *FileStore) healCompressedPair(ctx context.Context, dir string, revision archiveRevision, plain *os.File, plainRevision archiveRevision, packed *os.File) error {
	packedRevision, err := openHistoryRevision(packed)
	if err != nil {
		return err
	}
	plainDigest, packedDigest := sha256.New(), sha256.New()
	if _, err := io.Copy(plainDigest, summaryReader{ctx, plain}); err != nil {
		return err
	}
	if _, err := decompressHistory(packedDigest, summaryReader{ctx, packed}); err != nil {
		return err
	}
	if string(plainDigest.Sum(nil)) != string(packedDigest.Sum(nil)) {
		return nil
	}
	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	if err := ctx.Err(); err != nil {
		return err
	}
	if current, err := revisionAt(dir); err != nil || current != revision {
		return err
	}
	if current, err := revisionAt(pathIn(dir, historyFile)); err != nil || current != plainRevision {
		return err
	}
	if current, err := revisionAt(pathIn(dir, historyGzip)); err != nil || current != packedRevision {
		return err
	}
	return dropPlainHistory(dir)
}

func openHistoryRevision(file *os.File) (archiveRevision, error) {
	var info unix.Stat_t
	if err := unix.Fstat(int(file.Fd()), &info); err != nil {
		return archiveRevision{}, err
	}
	return diskRevision(info), nil
}

func sameHistoryFile(path string, file *os.File) (bool, error) {
	named, err := os.Lstat(path)
	if err != nil {
		return false, err
	}
	opened, err := file.Stat()
	return err == nil && os.SameFile(named, opened), err
}

func dropPlainHistory(dir string) error {
	if err := os.Remove(pathIn(dir, historyFile)); err != nil {
		return err
	}
	return syncDirectory(dir)
}

func openRegularHistory(path string) (*os.File, fs.FileInfo, error) {
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NONBLOCK|syscall.O_NOFOLLOW, 0)
	if err != nil {
		return nil, nil, err
	}
	info, err := file.Stat()
	if err == nil && !info.Mode().IsRegular() {
		err = fmt.Errorf("history %q is not a regular file", path)
	}
	if err != nil {
		file.Close()
		return nil, nil, err
	}
	return file, info, nil
}

func decompressHistory(dst io.Writer, src io.Reader) (int64, error) {
	gzipReader, err := gzip.NewReader(src)
	if err != nil {
		return 0, compressedReadError(err)
	}
	defer gzipReader.Close()
	n, err := io.Copy(dst, gzipReader)
	return n, compressedReadError(err)
}

func compressedReadError(err error) error {
	var deflate flate.CorruptInputError
	if errors.Is(err, gzip.ErrHeader) || errors.Is(err, gzip.ErrChecksum) ||
		errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) || errors.As(err, &deflate) {
		return errors.Join(ErrArchiveCorrupt, err)
	}
	return err
}

func unlinkIfPresent(path string) error {
	err := syscall.Unlink(path)
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	return err
}

// restoreCompressedHistory publishes plain bytes only after the gzip checksum passes.
// Its caller serializes mutations of the session directory.
func restoreCompressedHistory(dir string) error {
	plain, packed := pathIn(dir, historyFile), pathIn(dir, historyGzip)
	if info, err := os.Lstat(plain); err == nil {
		if !info.Mode().IsRegular() {
			return fmt.Errorf("history %q is not a regular file", plain)
		}
		return unlinkIfPresent(packed)
	} else if !errors.Is(err, fs.ErrNotExist) {
		return err
	}
	file, info, err := openRegularHistory(packed)
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	defer file.Close()
	if err := replaceFile(plain, pathIn(dir, historyTemp+"."+rand.Text()), func(dst *os.File) error {
		if err := dst.Chmod(info.Mode().Perm()); err != nil {
			return err
		}
		_, err := decompressHistory(dst, file)
		return err
	}, (*os.File).Sync); err != nil {
		if errors.Is(err, ErrArchiveCorrupt) {
			return fmt.Errorf("archived history at %s is unreadable: %w; repair or remove the damaged .gz there to restore it", packed, err)
		}
		return err
	}
	if err := syncDirectory(dir); err != nil {
		return err
	}
	if err := unlinkIfPresent(packed); err != nil {
		return err
	}
	return syncDirectory(dir)
}

func cleanArchiveTemps(dir string) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		slog.Warn("Could not inspect archive history staging files", "path", dir, "error", err)
		return
	}
	for _, entry := range entries {
		name := entry.Name()
		if name == historyTemp || strings.HasPrefix(name, historyTemp+".") {
			if err := unlinkIfPresent(pathIn(dir, name)); err != nil {
				slog.Warn("Could not remove archive history staging file", "path", pathIn(dir, name), "error", err)
			}
		}
	}
}
