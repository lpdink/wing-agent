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
)

const appendIntentFile = ".wing-history-append"

// historyAppendIntent is armed durably before an existing history is changed.
// A confirmed intent is only published after the new history itself was synced.
// ErrAppendPublicationUnknown means the history was synced, but neither the
// completion witness nor a rollback could be confirmed.
var ErrAppendPublicationUnknown = errors.New("history append publication outcome unknown")

type historyAppendIntent struct {
	PreviousSize int64 `json:"previous_size"`
	Confirmed    bool  `json:"confirmed,omitempty"`
}

func liveAppendIntent(dir string) (*historyAppendIntent, error) {
	return readAppendIntent(func(name string, flags int, mode fs.FileMode) (*os.File, error) {
		return os.OpenFile(pathIn(dir, name), flags, mode)
	})
}

func readAppendIntent(open func(string, int, fs.FileMode) (*os.File, error)) (*historyAppendIntent, error) {
	file, err := open(appendIntentFile, os.O_RDONLY|syscall.O_NONBLOCK|syscall.O_NOFOLLOW, 0)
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
	var state struct {
		PreviousSize *int64 `json:"previous_size"`
		Confirmed    bool   `json:"confirmed"`
	}
	if err := json.Unmarshal(data, &state); err != nil || state.PreviousSize == nil || *state.PreviousSize < noPreviousHistory {
		return nil, ErrInvalidRecord
	}
	return &historyAppendIntent{PreviousSize: *state.PreviousSize, Confirmed: state.Confirmed}, nil
}

func (s *FileStore) writeAppendIntent(dir string, state historyAppendIntent) error {
	data := fmt.Appendf(nil, `{"previous_size":%d,"confirmed":%t}`, state.PreviousSize, state.Confirmed)
	if err := publishFile(pathIn(dir, appendIntentFile), func(file *os.File) error {
		_, err := file.Write(data)
		return err
	}, s.syncAppendIntent); err != nil {
		return err
	}
	return s.syncAppendPublication(dir)
}

func (s *FileStore) syncAppendPublication(dir string) error {
	if first := s.syncAppendDir(dir); first != nil {
		if retry := s.syncAppendDir(dir); retry != nil {
			return errors.Join(first, retry)
		}
	}
	return nil
}

// A successfully synced completion witness and its absence have the same
// meaning. Cleanup can therefore leave or resurrect the completed witness
// without losing history that has already been acknowledged.
func (s *FileStore) cleanAppendIntent(id, dir string) bool {
	if err := s.unlinkAppendIntent(pathIn(dir, appendIntentFile)); err != nil && !errors.Is(err, fs.ErrNotExist) {
		slog.Warn("Could not clean up history append intent", "session_id", id, "error", err)
		return false
	}
	return true
}

// appendBoundary consults the durable witness. A live owner also keeps its old
// view if publishing a completion witness was visible before directory sync
// failed. A new FileStore can confirm such a publication because the history
// was already synced before its completion witness was written.
func (s *FileStore) appendBoundary(id, dir string, intent *historyAppendIntent, live bool) (int64, bool, error) {
	if live {
		if offset, ok := s.appendPublish.Load(id); ok {
			return offset.(int64), true, nil
		}
	}
	if intent == nil {
		return 0, false, nil
	}
	if !intent.Confirmed {
		return intent.PreviousSize, true, nil
	}
	if err := s.syncAppendPublication(dir); err != nil {
		return 0, false, errors.Join(ErrRecoveryRequired, err)
	}
	s.cleanAppendIntent(id, dir)
	return 0, false, nil
}

// settleAppend restores an abandoned ordinary append before a binding write.
// A synced rollback makes either survival or removal of the intent safe. A
// binding transaction nevertheless needs the removal confirmed before writing.
func (s *FileStore) settleAppend(id, dir string) error {
	intent, err := liveAppendIntent(dir)
	if err != nil {
		return errors.Join(ErrRecoveryRequired, err)
	}
	offset, recovering, err := s.appendBoundary(id, dir, intent, true)
	if err != nil || !recovering {
		return err
	}
	if err := s.writeAppendIntent(dir, historyAppendIntent{PreviousSize: offset}); err != nil {
		return historyRecoveryError(id, offset, err)
	}
	if err := s.restoreAppendHistory(dir, offset); err != nil {
		return historyRecoveryError(id, offset, err)
	}
	if err := s.unlinkAppendIntent(pathIn(dir, appendIntentFile)); err != nil && !errors.Is(err, fs.ErrNotExist) {
		return historyRecoveryError(id, offset, err)
	}
	if err := s.syncAppendPublication(dir); err != nil {
		return historyRecoveryError(id, offset, err)
	}
	s.appendPublish.Delete(id)
	return nil
}

func (s *FileStore) restoreAppendHistory(dir string, offset int64) error {
	if err := s.restoreBindingHistory(dir, offset); err != nil {
		return err
	}
	if offset == noPreviousHistory {
		return s.syncAppendPublication(dir)
	}
	return nil
}

func (s *FileStore) confirmAppend(id, dir string, previous int64) (WriteResult, error) {
	if err := s.writeAppendIntent(dir, historyAppendIntent{PreviousSize: previous, Confirmed: true}); err != nil {
		return s.abortAppendPublication(id, dir, previous, err)
	}
	s.cleanAppendIntent(id, dir)
	return Committed, nil
}

func (s *FileStore) abortAppendPublication(id, dir string, previous int64, cause error) (WriteResult, error) {
	s.appendPublish.Store(id, previous)
	state, inspectErr := liveAppendIntent(dir)
	if inspectErr == nil && state != nil && !state.Confirmed && state.PreviousSize == previous {
		// The completion witness did not replace the durable pending one.
		return Indeterminate, historyRecoveryError(id, previous, cause)
	}
	// The visible completion witness could otherwise be confirmed by a
	// restarted process. Re-arm the old prefix before reporting failure.
	rearmErr := s.writeAppendIntent(dir, historyAppendIntent{PreviousSize: previous})
	if rearmErr == nil {
		s.appendPublish.Delete(id)
		return Indeterminate, historyRecoveryError(id, previous, cause)
	}
	rollbackErr := s.restoreAppendHistory(dir, previous)
	if rollbackErr == nil {
		if s.cleanAppendIntent(id, dir) {
			s.appendPublish.Delete(id)
		}
		return NotCommitted, errors.Join(cause, rearmErr)
	}
	// All settlement paths failed. Keep the live prefix and let a fresh
	// process decide only when it has new evidence from the filesystem.
	return Indeterminate, historyRecoveryError(id, previous, errors.Join(ErrAppendPublicationUnknown, cause, inspectErr, rearmErr, rollbackErr))
}
