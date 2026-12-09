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
	dir := pathIn(root, id)
	directory, err := realDirectory(dir)
	if err != nil || !directory {
		if offset, pending := s.appendPublish.Load(id); live && pending {
			return nil, 0, historyRecoveryError(id, offset.(int64), errors.Join(fs.ErrNotExist, err))
		}
		return nil, 0, err
	}
	appendIntent, err := liveAppendIntent(dir)
	if err != nil {
		return nil, 0, errors.Join(ErrRecoveryRequired, err)
	}
	offset, recovering, err := s.appendBoundary(id, dir, appendIntent, live)
	if err != nil {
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
			err = historyRecoveryError(id, offset, err)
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
	intent, err := liveAppendIntent(dir)
	if err != nil {
		return Indeterminate, errors.Join(ErrRecoveryRequired, err)
	}
	previous, recovering, err := s.appendBoundary(id, dir, intent, true)
	if err != nil {
		return Indeterminate, err
	}
	if recovering && previous == noPreviousHistory {
		return s.appendFirstHistory(id, dir, path, prepared, true)
	}
	file, err := os.OpenFile(path, os.O_RDWR|os.O_APPEND|syscall.O_NONBLOCK, 0)
	if err != nil {
		if recovering {
			return Indeterminate, historyRecoveryError(id, previous, err)
		}
		if !errors.Is(err, fs.ErrNotExist) {
			return NotCommitted, err
		}
		return s.appendFirstHistory(id, dir, path, prepared, false)
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		return NotCommitted, err
	}
	if !info.Mode().IsRegular() {
		return NotCommitted, errors.New("history is not a regular file")
	}
	start := info.Size()
	if recovering {
		start = previous
	}
	pending := historyAppendIntent{PreviousSize: start}
	// The old boundary must be durable even if the subsequent append and
	// its rollback both fail, including before a process restart.
	if err := s.writeAppendIntent(dir, pending); err != nil {
		if recovering {
			return Indeterminate, historyRecoveryError(id, start, err)
		}
		return NotCommitted, err
	}
	if recovering {
		if err := s.restoreTail(file, start); err != nil {
			return Indeterminate, historyRecoveryError(id, start, err)
		}
		s.appendPublish.Delete(id)
	}
	writeErr := s.writeBatch(file, start, prepared)
	if writeErr == nil {
		writeErr = s.syncAppendHistory(file)
	}
	if writeErr != nil {
		if rollbackErr := s.restoreTail(file, start); rollbackErr != nil {
			return Indeterminate, historyRecoveryError(id, start, errors.Join(writeErr, rollbackErr))
		}
		s.cleanAppendIntent(id, dir)
		return NotCommitted, writeErr
	}
	return s.confirmAppend(id, dir, start)
}

func (s *FileStore) appendFirstHistory(id, dir, path string, records []json.RawMessage, recovering bool) (WriteResult, error) {
	// The file is staged and synced before its first rename. The intent
	// also covers a crash after that rename but before its confirmation.
	const previous = noPreviousHistory
	// Include a freshly claimed session directory in the publication fence.
	if err := s.syncAppendPublication(s.root); err != nil {
		if recovering {
			return Indeterminate, historyRecoveryError(id, previous, err)
		}
		return NotCommitted, err
	}
	if err := s.writeAppendIntent(dir, historyAppendIntent{PreviousSize: previous}); err != nil {
		if recovering {
			return Indeterminate, historyRecoveryError(id, previous, err)
		}
		return NotCommitted, err
	}
	if recovering {
		if err := s.restoreAppendHistory(dir, previous); err != nil {
			return Indeterminate, historyRecoveryError(id, previous, err)
		}
		s.appendPublish.Delete(id)
	}
	err := publishFile(path, func(file *os.File) error { return s.writeBatch(file, 0, records) }, s.syncHistory)
	if err != nil {
		s.cleanAppendIntent(id, dir)
		return NotCommitted, err
	}
	// Make the new history name durable before a cold reader can see confirmation.
	if err := s.syncAppendDir(dir); err != nil {
		return Indeterminate, historyRecoveryError(id, previous, err)
	}
	return s.confirmAppend(id, dir, previous)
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
