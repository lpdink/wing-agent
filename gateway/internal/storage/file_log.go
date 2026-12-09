package storage

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"log/slog"
	"os"
	"sync"
	"syscall"
)

type fileLog struct {
	store      *FileStore
	id         string
	generation uint64
	mu         sync.Mutex // guards the handle’s canonical ID and seal
	sealed     bool
}

func (l *fileLog) Seal() {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.sealed = true
	l.store.bindingPublish.CompareAndDelete(l.id, l)
}

func (l *fileLog) Scan(yield func(json.RawMessage) bool) error {
	l.mu.Lock()
	s := l.store
	id, unlock, err := s.lockSession(l.id, false, false)
	if err != nil {
		l.mu.Unlock()
		return err
	}
	file, size, err := s.historySnapshot(s.root, id, true)
	unlock()
	l.mu.Unlock()
	if err != nil || file == nil {
		return err
	}
	defer file.Close()
	return scanHistory(file, size, yield)
}

func (s *FileStore) historySnapshot(root, id string, live bool) (*os.File, int64, error) {
	offset, recovering := s.confirmedOffset(id)
	recovering = recovering && live
	dir := pathIn(root, id)
	directory, err := realDirectory(dir)
	if err != nil || !directory {
		if recovering {
			return nil, 0, s.recoverError(id, errors.Join(fs.ErrNotExist, err))
		}
		return nil, 0, err
	}
	if live {
		intent, err := liveBindingState(dir)
		if err != nil {
			return nil, 0, errors.Join(ErrRecoveryRequired, err)
		}
		if err := s.confirmBindingRead(id, dir, intent); err != nil {
			return nil, 0, err
		}
		if intent != nil && intent.staged {
			offset, recovering = intent.previousSize, true
		}
	}
	return s.openHistorySnapshot(id, offset, recovering, func() (*os.File, error) {
		return os.Open(pathIn(dir, historyFile))
	})
}

func (s *FileStore) openHistorySnapshot(id string, offset int64, recovering bool, open func() (*os.File, error)) (*os.File, int64, error) {
	if recovering && offset == noPreviousHistory {
		return nil, 0, nil
	}
	f, err := open()
	if err != nil {
		if recovering {
			return nil, 0, historyRecoveryError(id, offset, err)
		}
		if errors.Is(err, fs.ErrNotExist) {
			err = nil
		}
		return nil, 0, err
	}
	info, err := f.Stat()
	if err == nil && !info.Mode().IsRegular() {
		err = errors.New("history is not a regular file")
	}
	if err == nil && recovering && info.Size() < offset {
		err = io.ErrUnexpectedEOF
	}
	if err != nil {
		_ = f.Close()
		if recovering {
			err = s.recoverError(id, err)
		}
		return nil, 0, err
	}
	if recovering {
		return f, offset, nil
	}
	return f, info.Size(), nil
}

func scanHistory(file io.Reader, size int64, yield func(json.RawMessage) bool) error {
	limited := &io.LimitedReader{R: file, N: size}
	reader := bufio.NewReader(limited)
	for {
		line, err := reader.ReadBytes('\n')
		if err != nil && !errors.Is(err, io.EOF) {
			return err
		}
		if errors.Is(err, io.EOF) && limited.N != 0 {
			return io.ErrUnexpectedEOF
		}
		line = bytes.Trim(line, " \t\r\n")
		if record := historyObject(line); record != nil && !yield(record) {
			return nil
		}
		if errors.Is(err, io.EOF) {
			return nil
		}
	}
}

func (l *fileLog) AppendBatch(records []json.RawMessage) (WriteResult, error) {
	if len(records) == 0 {
		return Committed, nil
	}
	prepared, err := prepareRecords(records)
	if err != nil {
		return NotCommitted, err
	}
	s := l.store
	l.mu.Lock()
	defer l.mu.Unlock()
	id, unlock, err := l.lockWrite(true)
	if err != nil {
		return NotCommitted, err
	}
	defer unlock()
	l.id = id
	dir := pathIn(s.root, id)
	if err := s.settleBinding(id, dir); err != nil {
		return Indeterminate, err
	}
	path := pathIn(dir, historyFile)
	previous, recovering := s.confirmedOffset(id)
	if recovering {
		directory, err := realDirectory(dir)
		if err != nil || !directory {
			return Indeterminate, s.recoverError(id, errors.Join(fs.ErrNotExist, err))
		}
	} else {
		info, err := stat(path)
		if err != nil {
			return NotCommitted, err
		}
		if info == nil {
			err := publishFile(path, func(file *os.File) error {
				return s.writeBatch(file, 0, prepared)
			}, s.syncHistory)
			if err != nil {
				return NotCommitted, err
			}
			return Committed, nil
		}
		if !info.Mode().IsRegular() {
			return NotCommitted, errors.New("history is not a regular file")
		}
	}
	flags := os.O_RDWR | os.O_APPEND
	file, err := os.OpenFile(path, flags, 0o666)
	if err != nil {
		if recovering {
			return Indeterminate, s.recoverError(id, err)
		}
		return NotCommitted, err
	}
	defer file.Close()
	if recovering {
		if err := s.restoreTail(file, previous); err != nil {
			return Indeterminate, s.recoverError(id, err)
		}
		s.recovery.Delete(id)
	}
	info, err := file.Stat()
	if err != nil {
		return NotCommitted, err
	}
	if !info.Mode().IsRegular() {
		return NotCommitted, errors.New("history is not a regular file")
	}
	start := info.Size()
	writeErr := s.writeBatch(file, start, prepared)
	if writeErr == nil {
		writeErr = s.syncHistory(file)
	}
	if writeErr != nil {
		if rollbackErr := s.restoreTail(file, start); rollbackErr != nil {
			s.recovery.Store(id, start)
			return Indeterminate, s.recoverError(id, errors.Join(writeErr, rollbackErr))
		}
		return NotCommitted, writeErr
	}
	return Committed, nil
}

func (s *FileStore) writeBatch(file *os.File, start int64, lines []json.RawMessage) error {
	// A previous process may have stopped before writing the final delimiter.
	if start > 0 {
		var last [1]byte
		if _, err := file.ReadAt(last[:], start-1); err != nil {
			return err
		}
		if last[0] != '\n' {
			if _, err := file.WriteString("\n"); err != nil {
				return err
			}
		}
	}
	return s.writeHistoryRecords(context.Background(), file, lines)
}

func (s *FileStore) writeHistoryRecords(ctx context.Context, file *os.File, lines []json.RawMessage) error {
	for _, line := range lines {
		if err := ctx.Err(); err != nil {
			return err
		}
		if _, err := s.writeHistory(file, append(line, '\n')); err != nil {
			return err
		}
	}
	return ctx.Err()
}

func (s *FileStore) restoreTail(file *os.File, offset int64) error {
	info, err := file.Stat()
	if err != nil {
		return err
	}
	if info.Size() < offset {
		return io.ErrUnexpectedEOF
	}
	if err := s.truncateHistory(file, offset); err != nil {
		return err
	}
	return s.syncHistory(file)
}

func (l *fileLog) lockWrite(create bool) (string, func(), error) {
	if l.sealed {
		return "", nil, ErrSealed
	}
	// Check the generation before doing any directory creation.
	s := l.store
	s.layout.RLock()
	id, err := s.canonicalID(l.id, true, create, &l.generation)
	if err != nil {
		s.layout.RUnlock()
		return "", nil, err
	}
	return id, s.lockCanonical(id), nil
}

func (l *fileLog) ReadAux(key string) (json.RawMessage, error) {
	name, err := auxName(key)
	if err != nil {
		return nil, err
	}
	s := l.store
	l.mu.Lock()
	defer l.mu.Unlock()
	id, unlock, err := s.lockSession(l.id, false, false)
	if err != nil {
		return nil, err
	}
	defer unlock()
	dir := pathIn(s.root, id)
	directory, err := realDirectory(dir)
	if err != nil || !directory {
		return nil, err
	}
	path := pathIn(dir, name)
	data, err := os.ReadFile(path)
	if errors.Is(err, fs.ErrNotExist) {
		return nil, nil
	}
	if err != nil || !validAux(data) {
		slog.Warn("Unreadable session auxiliary file", "path", path, "error", err)
		if !l.sealed && s.archiveGeneration[id] <= l.generation {
			if err := syscall.Unlink(path); err != nil && !errors.Is(err, fs.ErrNotExist) {
				slog.Warn("Could not remove corrupted session auxiliary file", "path", path, "error", err)
			}
		}
		return nil, nil
	}
	return data, nil
}

func (l *fileLog) WriteAux(key string, data json.RawMessage) error {
	name, err := auxName(key)
	if err != nil {
		return err
	}
	if !validAux(data) {
		return fmt.Errorf("auxiliary file %q: %w", key, ErrInvalidRecord)
	}
	s := l.store
	l.mu.Lock()
	defer l.mu.Unlock()
	id, unlock, err := l.lockWrite(true)
	if err != nil {
		return err
	}
	defer unlock()
	return atomicWrite(pathIn(pathIn(s.root, id), name), data)
}

func (l *fileLog) DeleteAux(key string) error {
	name, err := auxName(key)
	if err != nil {
		return err
	}
	s := l.store
	l.mu.Lock()
	defer l.mu.Unlock()
	id, unlock, err := l.lockWrite(false)
	if err != nil {
		return err
	}
	defer unlock()
	dir := pathIn(s.root, id)
	directory, err := realDirectory(dir)
	if err != nil || !directory {
		return err
	}
	err = syscall.Unlink(pathIn(dir, name))
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	return err
}
