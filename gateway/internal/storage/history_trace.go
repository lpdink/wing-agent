package storage

import (
	"context"
	"os"
)

// OpenHistoryForTrace opens the confirmed history for a discovered session ID.
// The caller owns the descriptor. A negative size identifies gzip; a frozen
// snapshot also permits a complete last record with no terminating newline.
func (s *FileStore) OpenHistoryForTrace(ctx context.Context, id string) (*os.File, int64, bool, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, 0, false, err
	}
	if err := ctx.Err(); err != nil {
		return nil, 0, false, err
	}
	var confirmed historyBatch
	defer func() { s.recordAppend(confirmed) }()
	file, size, live, err := s.openLiveTrace(ctx, id, &confirmed)
	if live || err != nil {
		return file, size, false, err
	}

	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	if err := ctx.Err(); err != nil {
		return nil, 0, false, err
	}
	root := pathIn(s.root, archiveDir)
	if exists, err := realDirectory(root); !exists || err != nil {
		return nil, 0, false, err
	}
	file, size, err = s.historySnapshot(root, id, nil)
	if file == nil && err == nil {
		// Restore may have moved the directory between the live and archive reads.
		file, size, _, err = s.openLiveTrace(ctx, id, &confirmed)
		return file, size, false, err
	}
	return file, size, true, err
}

func (s *FileStore) openLiveTrace(ctx context.Context, id string, confirmed *historyBatch) (*os.File, int64, bool, error) {
	s.layout.RLock()
	unlock := s.lockCanonical(id)
	defer unlock()
	if err := ctx.Err(); err != nil {
		return nil, 0, false, err
	}
	exists, err := realDirectory(pathIn(s.root, id))
	if !exists || err != nil {
		return nil, 0, false, err
	}
	file, size, err := s.historySnapshot(s.root, id, confirmed)
	return file, size, true, err
}
