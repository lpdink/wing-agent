package storage

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"log/slog"
	"os"
	"syscall"
	"time"
)

const (
	bindingIntentFile = ".wing-binding-intent"
	bindingStageFile  = ".wing-binding-metadata"
	noPreviousHistory = -1
)

// ErrBindingUnconfirmed identifies a visible rename awaiting durable confirmation.
var ErrBindingUnconfirmed = errors.New("binding publication is not confirmed")

// Sealing releases the live read barrier, but the batch belongs to the
// publication until a successful directory sync confirms it.
type bindingPublication struct {
	owner *fileLog
	batch historyBatch
}

func (s *FileStore) bindingPublication(id string) bindingPublication {
	value, _ := s.bindingPublish.Load(id)
	publication, _ := value.(bindingPublication)
	return publication
}

type bindingState struct {
	previousSize int64
	staged       bool
}

func liveBindingState(dir string) (*bindingState, error) {
	return readBindingState(
		func(name string) (fs.FileInfo, error) { return os.Lstat(pathIn(dir, name)) },
		func(name string, flags int, mode fs.FileMode) (*os.File, error) {
			return os.OpenFile(pathIn(dir, name), flags, mode)
		},
	)
}

func readBindingState(lstat func(string) (fs.FileInfo, error), open func(string, int, fs.FileMode) (*os.File, error)) (*bindingState, error) {
	file, err := open(bindingIntentFile, os.O_RDONLY|syscall.O_NONBLOCK|syscall.O_NOFOLLOW, 0)
	if errors.Is(err, fs.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		return nil, err
	}
	if !info.Mode().IsRegular() || info.Size() > 1024 {
		return nil, ErrInvalidRecord
	}
	data, err := io.ReadAll(io.LimitReader(file, 1024))
	if err != nil {
		return nil, err
	}
	var intent struct {
		PreviousSize *int64 `json:"previous_size"`
	}
	if err := json.Unmarshal(data, &intent); err != nil || intent.PreviousSize == nil || *intent.PreviousSize < noPreviousHistory {
		return nil, ErrInvalidRecord
	}
	stage, err := lstat(bindingStageFile)
	switch {
	case errors.Is(err, fs.ErrNotExist):
		return &bindingState{previousSize: *intent.PreviousSize}, nil
	case err != nil:
		return nil, err
	case !stage.Mode().IsRegular():
		return nil, ErrInvalidRecord
	default:
		return &bindingState{previousSize: *intent.PreviousSize, staged: true}, nil
	}
}

// CommitBinding installs metadata and its history records together. The rename
// consumes the stage, and a directory sync confirms that publication even
// when the new metadata equals the old metadata byte for byte.
func (l *fileLog) CommitBinding(meta Metadata, records []json.RawMessage) (result WriteResult, err error) {
	started := time.Now()
	var batch, confirmed historyBatch
	defer func() {
		l.store.recordAppend(confirmed)
		l.store.recordWrite(result, err, batch)
	}()
	data, err := encodeMetadata(meta)
	if err != nil {
		return NotCommitted, err
	}
	prepared, err := prepareRecords(records)
	if err != nil {
		return NotCommitted, err
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	id, unlock, err := l.lockWrite(true)
	if err != nil {
		return NotCommitted, err
	}
	defer unlock()
	l.id = id
	result, err = l.commitBinding(id, data, prepared, &batch, &confirmed)
	batch.elapsed = time.Since(started)
	if errors.Is(err, ErrBindingUnconfirmed) {
		l.store.bindingPublish.Store(id, bindingPublication{owner: l, batch: batch})
	}
	return result, err
}

func (l *fileLog) commitBinding(id string, data []byte, records []json.RawMessage, batch, confirmed *historyBatch) (WriteResult, error) {
	s := l.store
	dir := pathIn(s.root, id)
	if err := s.settleBinding(id, dir, confirmed); err != nil {
		return Indeterminate, err
	}
	if err := s.settleAppend(id, dir); err != nil {
		return Indeterminate, err
	}
	metaPath := pathIn(dir, metadataFile)
	info, err := stat(metaPath)
	if err != nil {
		return NotCommitted, err
	}
	if info != nil && !info.Mode().IsRegular() {
		return NotCommitted, fmt.Errorf("metadata %q: %w", metaPath, fs.ErrInvalid)
	}
	if len(records) == 0 {
		if err := atomicWrite(metaPath, data); err != nil {
			return NotCommitted, err
		}
		return Committed, nil
	}
	historyPath := pathIn(dir, historyFile)
	previous := int64(noPreviousHistory)
	info, err = stat(historyPath)
	if err != nil {
		return NotCommitted, err
	}
	if info == nil {
		if _, err := os.Lstat(historyPath); !errors.Is(err, fs.ErrNotExist) {
			return NotCommitted, fmt.Errorf("inspect missing history %q: %w", historyPath, errors.Join(fs.ErrInvalid, err))
		}
		if err := restoreCompressedHistory(dir); err != nil {
			return NotCommitted, err
		}
		info, err = stat(historyPath)
		if err != nil {
			return NotCommitted, err
		}
	}
	if info != nil {
		if !info.Mode().IsRegular() {
			return NotCommitted, fmt.Errorf("history %q: %w", historyPath, fs.ErrInvalid)
		}
		previous = info.Size()
	}
	// Fence a prior intent removal before reusing the staging name.
	if err := s.syncBindingDir(dir); err != nil {
		return NotCommitted, err
	}
	stage := pathIn(dir, bindingStageFile)
	if err := stageFile(metaPath, stage, func(file *os.File) error {
		_, err := file.Write(data)
		return err
	}, (*os.File).Sync); err != nil {
		return NotCommitted, err
	}
	// Sync the stage first so any durable intent has a durable witness.
	if err := s.syncBindingDir(dir); err != nil {
		return NotCommitted, err
	}
	intent := fmt.Appendf(nil, `{"previous_size":%d}`, previous)
	if err := atomicWrite(pathIn(dir, bindingIntentFile), intent); err != nil {
		return NotCommitted, err
	}
	if err := s.syncBindingDir(dir); err != nil {
		return NotCommitted, err
	}
	if err := s.appendBindingHistory(dir, previous, records, batch); err != nil {
		return s.abortBinding(id, dir, err, confirmed)
	}
	if err := os.Rename(stage, metaPath); err != nil {
		return s.abortBinding(id, dir, err, confirmed)
	}
	if err := s.syncBindingPublication(dir); err != nil {
		return Indeterminate, errors.Join(ErrBindingUnconfirmed, err)
	}
	s.cleanPublishedBinding(id, dir)
	return Committed, nil
}

// ConfirmBinding retries the rename's directory sync for the log that owns the
// publication. The owner can then apply the original history plan once.
func (l *fileLog) ConfirmBinding() error {
	var confirmed historyBatch
	defer func() { l.store.recordAppend(confirmed) }()
	l.mu.Lock()
	defer l.mu.Unlock()
	id, unlock, err := l.lockWrite(false)
	if err != nil {
		return err
	}
	defer unlock()
	s := l.store
	publication := s.bindingPublication(id)
	if publication.owner != l {
		return ErrBindingUnconfirmed
	}
	dir := pathIn(s.root, id)
	state, err := liveBindingState(dir)
	if err != nil || state == nil || state.staged {
		return errors.Join(ErrBindingUnconfirmed, ErrRecoveryRequired, err)
	}
	if err := s.syncBindingPublication(dir); err != nil {
		return err
	}
	confirmed = publication.batch
	s.bindingPublish.Delete(id)
	s.cleanPublishedBinding(id, dir)
	return nil
}

func (s *FileStore) syncBindingPublication(dir string) error {
	if first := s.syncBindingDir(dir); first != nil {
		if retry := s.syncBindingDir(dir); retry != nil {
			return errors.Join(ErrRecoveryRequired, first, retry)
		}
	}
	return nil
}

func (s *FileStore) cleanPublishedBinding(id, dir string) {
	if err := s.unlinkBindingIntent(pathIn(dir, bindingIntentFile)); err != nil {
		slog.Warn("Could not finish binding commit cleanup", "session_id", id, "error", err)
	}
}

// A cold reader may confirm an abandoned publication. A live owner must apply
// the original plan before other storage operations can use the new binding.
func (s *FileStore) confirmBindingRead(id, dir string, state *bindingState, confirmed *historyBatch) error {
	publication := s.bindingPublication(id)
	if publication.owner != nil {
		return ErrRecoveryRequired
	}
	if err := s.confirmColdBinding(id, dir, state, publication, confirmed); err != nil {
		return err
	}
	if state != nil && !state.staged {
		s.cleanPublishedBinding(id, dir)
	}
	return nil
}

// Callers hold the canonical session lock or the exclusive layout lock.
// A vanished or staged witness cannot confirm a previously published batch.
func (s *FileStore) confirmColdBinding(id, dir string, state *bindingState, publication bindingPublication, confirmed *historyBatch) error {
	if state != nil && !state.staged {
		if err := s.syncBindingPublication(dir); err != nil {
			return err
		}
		if publication.batch.bytes != 0 {
			*confirmed = publication.batch
		}
	}
	if publication.batch.bytes != 0 {
		s.bindingPublish.Delete(id)
	}
	return nil
}

func (s *FileStore) appendBindingHistory(dir string, previous int64, records []json.RawMessage, batch *historyBatch) (err error) {
	flags := os.O_RDWR | os.O_APPEND
	if previous == noPreviousHistory {
		flags |= os.O_CREATE | os.O_EXCL
	}
	file, err := os.OpenFile(pathIn(dir, historyFile), flags, 0o666)
	if err != nil {
		return err
	}
	defer func() { err = errors.Join(err, file.Close()) }()
	if err := s.writeBatch(file, max(0, previous), records, batch); err != nil {
		return err
	}
	if err := s.syncHistory(file); err != nil {
		return err
	}
	if previous == noPreviousHistory {
		return s.syncBindingDir(dir)
	}
	return nil
}

func (s *FileStore) abortBinding(id, dir string, cause error, confirmed *historyBatch) (WriteResult, error) {
	if err := s.settleBinding(id, dir, confirmed); err != nil {
		return Indeterminate, errors.Join(cause, err)
	}
	return NotCommitted, cause
}

// settleBinding runs under the canonical write lock. Readers do not need to
// repair an abandoned append to read its previous confirmed history.
func (s *FileStore) settleBinding(id, dir string, confirmed *historyBatch) error {
	publication := s.bindingPublication(id)
	if publication.owner != nil {
		return ErrRecoveryRequired
	}
	exists, err := realDirectory(dir)
	if err != nil || !exists {
		return err
	}
	state, err := liveBindingState(dir)
	if err != nil {
		return errors.Join(ErrRecoveryRequired, err)
	}
	if err := s.confirmColdBinding(id, dir, state, publication, confirmed); err != nil {
		return err
	}
	if state != nil {
		if state.staged {
			if err := s.restoreBindingHistory(dir, state.previousSize); err != nil {
				return errors.Join(ErrRecoveryRequired, err)
			}
			if err := s.syncBindingDir(dir); err != nil {
				return err
			}
		}
		if err := s.unlinkBindingIntent(pathIn(dir, bindingIntentFile)); err != nil {
			return err
		}
	}
	stage := pathIn(dir, bindingStageFile)
	if _, err := os.Lstat(stage); errors.Is(err, fs.ErrNotExist) {
		return nil
	} else if err != nil {
		return err
	}
	// The abort witness must stay present until intent removal is durable.
	if err := s.syncBindingDir(dir); err != nil {
		return err
	}
	return syscall.Unlink(stage)
}

func (s *FileStore) restoreBindingHistory(dir string, previous int64) (err error) {
	path := pathIn(dir, historyFile)
	if previous == noPreviousHistory {
		if err := s.unlinkHistory(path); err != nil && !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		return nil
	}
	file, err := os.OpenFile(path, os.O_RDWR|syscall.O_NONBLOCK, 0)
	if err != nil {
		return err
	}
	defer func() { err = errors.Join(err, file.Close()) }()
	return s.restoreTail(file, previous)
}

func (l *memoryLog) CommitBinding(meta Metadata, records []json.RawMessage) (WriteResult, error) {
	data, err := encodeMetadata(meta)
	if err != nil {
		return NotCommitted, err
	}
	prepared, err := prepareRecords(records)
	if err != nil {
		return NotCommitted, err
	}
	l.store.mu.Lock()
	defer l.store.mu.Unlock()
	if l.sealed {
		return NotCommitted, ErrSealed
	}
	l.session.metadata = data
	l.session.records = append(l.session.records, prepared...)
	return Committed, nil
}
