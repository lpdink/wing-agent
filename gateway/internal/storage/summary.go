package storage

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"syscall"
)

// Summary holds the storage facts used to build a live session listing.
type Summary struct {
	ID               string
	Metadata         Metadata
	FirstUserMessage *string
}

func firstUserTitle(scan func(func(json.RawMessage) bool) error) *string {
	var title *string
	imageOnly := false
	err := scan(func(raw json.RawMessage) bool {
		var record struct {
			Role    string            `json:"role"`
			Content string            `json:"content"`
			Media   []json.RawMessage `json:"media"`
		}
		if json.Unmarshal(raw, &record) != nil || record.Role != "user" {
			return true
		}
		if record.Content != "" {
			count := 0
			for offset := range record.Content {
				if count == 100 {
					record.Content = record.Content[:offset]
					break
				}
				count++
			}
			title = &record.Content
			return false
		}
		imageOnly = imageOnly || len(record.Media) > 0
		return true
	})
	if err != nil {
		return nil
	}
	if title == nil && imageOnly {
		image := "[image message]"
		title = &image
	}
	return title
}

func sessionDirs(root string) ([]string, error) {
	entries, err := os.ReadDir(root)
	if errors.Is(err, fs.ErrNotExist) {
		return []string{}, nil
	}
	if err != nil {
		return nil, err
	}
	ids := make([]string, 0, len(entries))
	for _, entry := range entries {
		if entry.IsDir() && validName(entry.Name()) {
			ids = append(ids, entry.Name())
		}
	}
	return ids, nil
}

func (s *FileStore) Exists(id string) (bool, error) {
	if err := ValidateSessionID(id); err != nil {
		return false, err
	}
	id, unlock, err := s.lockSession(id, false, false)
	if err != nil {
		return false, err
	}
	defer unlock()
	dir := pathIn(s.root, id)
	directory, err := realDirectory(dir)
	if err != nil || !directory {
		return false, err
	}
	meta, err := stat(pathIn(dir, metadataFile))
	if err != nil || meta != nil {
		return meta != nil, err
	}
	history, err := stat(pathIn(dir, historyFile))
	return history != nil, err
}

func isListed(dir string, meta Metadata) (bool, error) {
	if len(meta.Tags) != 0 {
		return true, nil
	}
	history, err := stat(pathIn(dir, historyFile))
	return history != nil, err
}

func (s *FileStore) IsListedSession(id string) (bool, error) {
	if err := ValidateSessionID(id); err != nil {
		return false, err
	}
	id, unlock, err := s.lockSession(id, false, false)
	if err != nil {
		return false, err
	}
	defer unlock()
	dir := pathIn(s.root, id)
	directory, err := realDirectory(dir)
	if err != nil || !directory {
		return false, err
	}
	return isListed(dir, valueMetadata(loadMetadata(dir)))
}

func valueMetadata(meta *Metadata) Metadata {
	if meta == nil {
		return Metadata{}
	}
	return *meta
}

func (s *FileStore) ListSummaries() ([]Summary, error) {
	return s.readSummaries(nil)
}

// ReadSummariesForIDs matches the stored spelling of each requested ID.
func (s *FileStore) ReadSummariesForIDs(ids []string) ([]Summary, error) {
	filters := make(map[string]bool, len(ids))
	for _, id := range ids {
		if err := ValidateSessionID(id); err != nil {
			return nil, err
		}
		filters[id] = true
	}
	if len(filters) == 0 {
		return []Summary{}, nil
	}
	return s.readSummaries(filters)
}

func (s *FileStore) readSummaries(filters map[string]bool) ([]Summary, error) {
	ids, err := sessionDirs(s.root)
	if err != nil {
		return nil, err
	}
	summaries := make([]Summary, 0, len(ids))
	for _, id := range ids {
		if filters != nil && !filters[id] {
			continue
		}
		summary, err := s.readSummary(id, false)
		if errors.Is(err, fs.ErrNotExist) || errors.Is(err, syscall.ENOTDIR) || errors.Is(err, syscall.ELOOP) {
			continue
		}
		if err != nil {
			return nil, err
		}
		if summary != nil {
			summaries = append(summaries, *summary)
		}
	}
	return summaries, nil
}

// ReadSummary looks up the session by its exact directory spelling.
func (s *FileStore) ReadSummary(id string) (*Summary, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	return s.readSummary(id, true)
}

func (s *FileStore) readSummary(id string, checkSpelling bool) (*Summary, error) {
	s.layout.RLock()
	unlock := s.lockCanonical(id)
	if checkSpelling {
		real, err := diskName(s.root, id, fs.ModeDir)
		if err != nil || real != id {
			unlock()
			return nil, err
		}
	}
	summary, file, size, err := s.summarySnapshot(id)
	unlock()
	if file != nil {
		defer file.Close()
		summary.FirstUserMessage = firstUserTitle(func(yield func(json.RawMessage) bool) error {
			return scanHistory(file, size, yield)
		})
	}
	return summary, err
}

func (s *FileStore) summarySnapshot(id string) (*Summary, *os.File, int64, error) {
	dir := pathIn(s.root, id)
	directory, err := realDirectory(dir)
	if err != nil || !directory {
		return nil, nil, 0, err
	}
	meta := valueMetadata(loadMetadata(dir))
	listed, err := isListed(dir, meta)
	if err != nil || !listed {
		return nil, nil, 0, err
	}
	summary := &Summary{ID: id, Metadata: meta}
	if meta.SessionName != nil && *meta.SessionName != "" {
		return summary, nil, 0, nil
	}
	file, size, _ := s.historySnapshot(s.root, id, true)
	return summary, file, size, nil
}
