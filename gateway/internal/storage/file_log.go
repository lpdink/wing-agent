package storage

import (
	"bufio"
	"compress/gzip"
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
	"time"
)

// ObserveAppend installs the history observer before the store is shared.
func (s *FileStore) ObserveAppend(observe func(elapsed time.Duration, bytes int64)) {
	s.onAppend = observe
}

// Count only the new JSONL payload. Publication can follow the physical write
// later, for example when confirming a binding or publishing a staged fork.
type historyBatch struct {
	elapsed time.Duration
	bytes   int64
}

func (s *FileStore) recordWrite(result WriteResult, err error, batch historyBatch) {
	switch {
	case result == Committed:
		s.recordAppend(batch)
	case result == Indeterminate:
		s.recordError("write_uncertain")
	case errors.Is(err, ErrSealed):
		s.recordError("sealed_drop")
	}
}

func (s *FileStore) recordAppend(batch historyBatch) {
	if batch.bytes > 0 && s.onAppend != nil {
		s.onAppend(batch.elapsed, batch.bytes)
	}
}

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
	if pending := l.store.bindingPublication(l.id); pending.owner == l {
		if pending.batch.bytes == 0 {
			l.store.bindingPublish.CompareAndDelete(l.id, pending)
		} else {
			l.store.bindingPublish.CompareAndSwap(l.id, pending, bindingPublication{batch: pending.batch})
		}
	}
}

func (l *fileLog) Scan(yield func(json.RawMessage) bool) error {
	return l.scan(yield, nil)
}

// ScanWithProjection tries project on seekable history. Declining a projection
// falls back to the ordinary scan. A read error always fails the entire load.
func ScanWithProjection(log MessageLog, project func(*HistorySnapshot) (bool, error), yield func(json.RawMessage) bool) error {
	if l, ok := log.(*fileLog); ok {
		return l.scan(yield, project)
	}
	return log.Scan(yield)
}

func (l *fileLog) scan(yield func(json.RawMessage) bool, project func(*HistorySnapshot) (bool, error)) error {
	l.mu.Lock()
	s := l.store
	id, unlock, err := s.lockSession(l.id, false, false)
	if err != nil {
		l.mu.Unlock()
		return err
	}
	var confirmed historyBatch
	file, size, err := s.historySnapshot(s.root, id, &confirmed)
	unlock()
	l.mu.Unlock()
	s.recordAppend(confirmed)
	if err != nil || file == nil {
		return err
	}
	defer file.Close()
	if project != nil && size > 0 {
		if ok, err := project(newHistorySnapshot(file, size)); ok || err != nil {
			return err
		}
	}
	return scanHistorySnapshot(file, size, yield)
}

// Only a live snapshot can confirm a binding. Its caller reports the batch after unlocking.
func (s *FileStore) historySnapshot(root, id string, confirmed *historyBatch) (*os.File, int64, error) {
	live := confirmed != nil
	dir := pathIn(root, id)
	directory, err := realDirectory(dir)
	if err != nil || !directory {
		if offset, pending := s.appendPublish.Load(id); live && pending {
			s.recordError("write_uncertain")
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
		if err := s.confirmBindingRead(id, dir, intent, confirmed); err != nil {
			return nil, 0, err
		}
		if intent != nil && intent.staged {
			offset, recovering = intent.previousSize, true
		}
	}
	file, size, err := s.openHistorySnapshot(id, offset, recovering, func() (*os.File, error) {
		return os.OpenFile(pathIn(dir, historyFile), os.O_RDONLY|syscall.O_NONBLOCK|syscall.O_NOFOLLOW, 0)
	})
	if file != nil || err != nil || recovering {
		return file, size, err
	}
	return compressedHistorySnapshot(func() (*os.File, error) {
		return os.OpenFile(pathIn(dir, historyGzip), os.O_RDONLY|syscall.O_NONBLOCK|syscall.O_NOFOLLOW, 0)
	})
}

func (s *FileStore) openHistorySnapshot(id string, offset int64, recovering bool, open func() (*os.File, error)) (*os.File, int64, error) {
	if recovering && offset == noPreviousHistory {
		return nil, 0, nil
	}
	f, err := open()
	if err != nil {
		if recovering {
			s.recordError("write_uncertain")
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
			s.recordError("write_uncertain")
			err = historyRecoveryError(id, offset, err)
		}
		return nil, 0, err
	}
	if recovering {
		return f, offset, nil
	}
	return f, info.Size(), nil
}

func compressedHistorySnapshot(open func() (*os.File, error)) (*os.File, int64, error) {
	file, err := open()
	if errors.Is(err, fs.ErrNotExist) {
		return nil, 0, nil
	}
	if err != nil {
		return nil, 0, err
	}
	info, err := file.Stat()
	if err == nil && !info.Mode().IsRegular() {
		err = errors.New("compressed history is not a regular file")
	}
	if err != nil {
		file.Close()
		return nil, 0, err
	}
	return file, compressedSnapshot, nil
}

func scanHistorySnapshot(file io.Reader, size int64, yield func(json.RawMessage) bool) error {
	if size != compressedSnapshot {
		return scanHistory(file, size, yield)
	}
	stream, err := gzip.NewReader(file)
	if err != nil {
		return compressedReadError(err)
	}
	defer stream.Close()
	finished, err := scanHistoryLines(stream, nil, yield)
	if err == nil && !finished {
		// A title can be found before the gzip trailer. Verify the remaining members too.
		_, err = io.Copy(io.Discard, stream)
	}
	return compressedReadError(err)
}

func scanHistory(file io.Reader, size int64, yield func(json.RawMessage) bool) error {
	limited := &io.LimitedReader{R: file, N: size}
	_, err := scanHistoryLines(limited, &limited.N, yield)
	return err
}

func scanHistoryLines(file io.Reader, remaining *int64, yield func(json.RawMessage) bool) (bool, error) {
	reader := bufio.NewReader(file)
	for {
		line, err := reader.ReadBytes('\n')
		if err != nil && !errors.Is(err, io.EOF) {
			return false, err
		}
		if errors.Is(err, io.EOF) && remaining != nil && *remaining != 0 {
			return false, io.ErrUnexpectedEOF
		}
		if record := ReadObject(line); record != nil && !yield(record) {
			return errors.Is(err, io.EOF), nil
		}
		if errors.Is(err, io.EOF) {
			return true, nil
		}
	}
}

func (l *fileLog) AppendBatch(records []json.RawMessage) (result WriteResult, err error) {
	if len(records) == 0 {
		return Committed, nil
	}
	started := time.Now()
	var batch, confirmed historyBatch
	defer func() {
		batch.elapsed = time.Since(started)
		l.store.recordAppend(confirmed)
		l.store.recordWrite(result, err, batch)
	}()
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
	if err := s.settleBinding(id, dir, &confirmed); err != nil {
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
		return s.appendFirstHistory(id, dir, path, prepared, true, &batch)
	}
	file, err := os.OpenFile(path, os.O_RDWR|os.O_APPEND|syscall.O_NONBLOCK, 0)
	if err != nil {
		if recovering {
			return Indeterminate, historyRecoveryError(id, previous, err)
		}
		if !errors.Is(err, fs.ErrNotExist) {
			return NotCommitted, err
		}
		if err := restoreCompressedHistory(dir); err != nil {
			return NotCommitted, err
		}
		file, err = os.OpenFile(path, os.O_RDWR|os.O_APPEND|syscall.O_NONBLOCK, 0)
		if errors.Is(err, fs.ErrNotExist) {
			return s.appendFirstHistory(id, dir, path, prepared, false, &batch)
		}
		if err != nil {
			return NotCommitted, err
		}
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
	writeErr := s.writeBatch(file, start, prepared, &batch)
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

func (s *FileStore) appendFirstHistory(id, dir, path string, records []json.RawMessage, recovering bool, batch *historyBatch) (WriteResult, error) {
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
	err := publishFile(path, func(file *os.File) error { return s.writeBatch(file, 0, records, batch) }, s.syncHistory)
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

func (s *FileStore) writeBatch(file *os.File, start int64, lines []json.RawMessage, batch *historyBatch) error {
	// A previous process may have stopped before writing the final delimiter.
	if start > 0 {
		var last [1]byte
		if _, err := file.ReadAt(last[:], start-1); err != nil {
			return err
		}
		if last[0] != '\n' {
			n, err := file.WriteString("\n")
			batch.bytes += int64(n)
			if err != nil {
				return err
			}
		}
	}
	return s.writeHistoryRecords(context.Background(), file, lines, batch)
}

func (s *FileStore) writeHistoryRecords(ctx context.Context, file *os.File, lines []json.RawMessage, batch *historyBatch) error {
	for _, line := range lines {
		if err := ctx.Err(); err != nil {
			return err
		}
		n, err := s.writeHistory(file, append(line, '\n'))
		if err != nil {
			return err
		}
		if n != len(line)+1 {
			return io.ErrShortWrite
		}
		batch.bytes += int64(n)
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
	if key == toolSlotA || key == toolSlotB {
		return readMetadataFile(context.Background(), path, os.OpenFile)
	}
	data, err := os.ReadFile(path)
	if errors.Is(err, fs.ErrNotExist) {
		return nil, nil
	}
	if err == nil && !validAux(data) {
		data = ReadObject(data)
	}
	if err != nil || data == nil {
		s.recordError("aux_corrupt")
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
		if errors.Is(err, ErrSealed) {
			s.recordError("sealed_drop")
		}
		return err
	}
	defer unlock()
	dir := pathIn(s.root, id)
	if key == toolSlotA || key == toolSlotB {
		path := pathIn(dir, name)
		if err := checkToolSlot(path); err != nil && !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		// Fence the previous metadata rename before reusing the inactive slot.
		if err := syncDirectory(dir); err != nil {
			return err
		}
		if err := atomicWrite(path, data); err != nil {
			return err
		}
		// The write descriptor predates chmod. Reopen with the final permissions.
		if err := checkToolSlot(path); err != nil {
			return err
		}
		return syncDirectory(dir)
	}
	return atomicWrite(pathIn(dir, name), data)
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
