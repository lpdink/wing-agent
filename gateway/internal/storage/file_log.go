package storage

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"log/slog"
	"os"
)

type fileLog struct {
	store      *FileStore
	id         string
	generation uint64
	sealed     bool // guarded by store.mu
}

func (l *fileLog) Seal() {
	l.store.mu.Lock()
	defer l.store.mu.Unlock()
	l.sealed = true
}

func (l *fileLog) Scan(yield func(json.RawMessage) bool) error {
	l.store.mu.Lock()
	file, size, err := l.snapshot()
	l.store.mu.Unlock()
	if err != nil || file == nil {
		return err
	}
	defer file.Close()
	return scanHistory(file, size, yield)
}

func (l *fileLog) snapshot() (*os.File, int64, error) {
	s := l.store
	id, err := diskName(s.root, l.id, fs.ModeDir)
	if err != nil {
		return nil, 0, err
	}
	if id == "" {
		id = l.id
	}
	return s.historySnapshot(s.root, id, true)
}

func (s *FileStore) historySnapshot(root, id string, live bool) (*os.File, int64, error) {
	offset, recovering := s.recovery[id]
	recovering = recovering && live
	f, err := os.Open(pathIn(pathIn(root, id), historyFile))
	if err != nil {
		if recovering {
			return nil, 0, s.recoverError(id, err)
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

func scanHistory(file *os.File, size int64, yield func(json.RawMessage) bool) error {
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
		if isJSONObject(line) && !yield(line) {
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
	s.mu.Lock()
	defer s.mu.Unlock()
	id, err := l.writeID()
	if err != nil {
		return NotCommitted, err
	}
	previous, recovering := s.recovery[id]
	if !recovering {
		id, err = s.claim(id)
		if err != nil {
			return NotCommitted, err
		}
		previous, recovering = s.recovery[id]
	}
	path := pathIn(pathIn(s.root, id), historyFile)
	flags := os.O_RDWR | os.O_APPEND
	if !recovering {
		flags |= os.O_CREATE
	}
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
		delete(s.recovery, id)
	}
	info, err := file.Stat()
	if err != nil {
		return NotCommitted, err
	}
	if !info.Mode().IsRegular() {
		return NotCommitted, errors.New("history is not a regular file")
	}
	start := info.Size()
	if err := s.writeBatch(file, start, prepared); err != nil {
		if rollbackErr := s.restoreTail(file, start); rollbackErr != nil {
			s.recovery[id] = start
			return Indeterminate, s.recoverError(id, errors.Join(err, rollbackErr))
		}
		return NotCommitted, err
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
	for _, line := range lines {
		if _, err := file.Write(line); err != nil {
			return err
		}
	}
	return s.syncHistory(file)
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

func (l *fileLog) writeID() (string, error) {
	if l.sealed {
		return "", ErrSealed
	}
	return l.store.liveWriteID(l.id, &l.generation)
}

func (l *fileLog) ReadAux(key string) (json.RawMessage, error) {
	name, err := auxName(key)
	if err != nil {
		return nil, err
	}
	s := l.store
	s.mu.Lock()
	defer s.mu.Unlock()
	path := pathIn(pathIn(s.root, l.id), name)
	data, err := os.ReadFile(path)
	if errors.Is(err, fs.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	if !isJSONObject(bytes.Trim(data, " \t\r\n")) {
		slog.Warn("Corrupted session auxiliary file", "path", path)
		if _, err := l.writeID(); err == nil {
			if err := os.Remove(path); err != nil {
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
	if !isJSONObject(bytes.Trim(data, " \t\r\n")) {
		return fmt.Errorf("auxiliary file %q: %w", key, ErrInvalidRecord)
	}
	s := l.store
	s.mu.Lock()
	defer s.mu.Unlock()
	id, err := l.writeID()
	if err != nil {
		return err
	}
	return atomicWrite(pathIn(pathIn(s.root, id), name), data)
}

func (l *fileLog) DeleteAux(key string) error {
	name, err := auxName(key)
	if err != nil {
		return err
	}
	s := l.store
	s.mu.Lock()
	defer s.mu.Unlock()
	id, err := l.writeID()
	if err != nil {
		return err
	}
	err = os.Remove(pathIn(pathIn(s.root, id), name))
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	return err
}
