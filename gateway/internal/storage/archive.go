package storage

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"log/slog"
	"os"
	"syscall"
	"time"
)

const archiveIndex = "index.json"

// ArchiveEntry is the on-disk snapshot used to list a frozen session.
type ArchiveEntry struct {
	ID              string   `json:"id"`
	Name            *string  `json:"name,omitempty"`
	Workspace       *string  `json:"workspace,omitempty"`
	TemplateName    *string  `json:"template_name,omitempty"`
	LastInteraction *string  `json:"last_interaction,omitempty"`
	ArchivedAt      *string  `json:"archived_at,omitempty"`
	Tags            []string `json:"tags"`
	ModelID         *string  `json:"model_id,omitempty"`
	ModelName       *string  `json:"model_name,omitempty"`
	ProviderName    *string  `json:"provider_name,omitempty"`
}

func (s *FileStore) ResolveArchivedID(id string) (string, error) {
	if err := ValidateSessionID(id); err != nil {
		return "", err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.resolveArchived(id)
}

func (s *FileStore) resolveArchived(id string) (string, error) {
	real, err := diskName(pathIn(s.root, archiveDir), id, fs.ModeDir)
	if errors.Is(err, syscall.ENOTDIR) {
		return "", nil
	}
	return real, err
}

func (s *FileStore) LoadArchivedMetadata(id string) (*Metadata, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	real, err := s.resolveArchived(id)
	if err != nil || real == "" {
		return nil, err
	}
	return loadMetadata(pathIn(pathIn(s.root, archiveDir), real)), nil
}

// Archive moves a session directory intact. An index write failure is recoverable
// on the next listing because the moved directory is authoritative.
func (s *FileStore) Archive(id string, at time.Time) error {
	return s.ArchiveBatch([]string{id}, at)[0]
}

// ArchiveBatch moves each session independently and publishes the index once.
// Each returned error corresponds to the input ID at the same position.
func (s *FileStore) ArchiveBatch(ids []string, at time.Time) []error {
	s.mu.Lock()
	defer s.mu.Unlock()
	results := make([]error, len(ids))
	updates := make(map[string]ArchiveEntry)
	archive := pathIn(s.root, archiveDir)
	stamp := at.Local().Truncate(time.Microsecond).Format("2006-01-02T15:04:05.999999")
	for i, id := range ids {
		entry, err := s.archiveOne(archive, id, stamp)
		if err == nil {
			updates[entry.ID] = entry
		}
		results[i] = err
	}
	if len(updates) != 0 {
		if _, err := s.reconcileArchive(archive, updates); err != nil {
			slog.Warn("Could not update archive index", "path", archive, "error", err)
		}
	}
	return results
}

func (s *FileStore) archiveOne(archive, id, stamp string) (ArchiveEntry, error) {
	if err := ValidateSessionID(id); err != nil {
		return ArchiveEntry{}, err
	}
	real, err := diskName(s.root, id, fs.ModeDir)
	if err != nil {
		return ArchiveEntry{}, err
	}
	if real == "" {
		return ArchiveEntry{}, fmt.Errorf("live session %q: %w", id, fs.ErrNotExist)
	}
	live := pathIn(s.root, real)
	if _, recovering := s.recovery[real]; recovering {
		return ArchiveEntry{}, fmt.Errorf("%w before archiving %q", ErrRecoveryRequired, real)
	}
	if err := os.MkdirAll(archive, 0o777); err != nil {
		return ArchiveEntry{}, err
	}
	target := pathIn(archive, real)
	if err := vacant(target); err != nil {
		return ArchiveEntry{}, err
	}
	meta := valueMetadata(loadMetadata(live))
	entry := s.archiveEntry(s.root, real, meta, true)
	entry.ArchivedAt = &stamp
	if err := os.Rename(live, target); err != nil {
		return ArchiveEntry{}, err
	}
	s.generation++
	s.archiveGeneration[real] = s.generation
	return entry, nil
}

func vacant(path string) error {
	_, err := os.Lstat(path)
	switch {
	case err == nil:
		return fmt.Errorf("%w: %s", ErrArchiveConflict, path)
	case errors.Is(err, fs.ErrNotExist):
		return nil
	default:
		return err
	}
}

// Unarchive restores the actual stored ID. The caller refreshes interaction time.
func (s *FileStore) Unarchive(id string) error {
	if err := ValidateSessionID(id); err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	real, err := s.resolveArchived(id)
	if err != nil {
		return err
	}
	if real == "" {
		return fmt.Errorf("archived session %q: %w", id, fs.ErrNotExist)
	}
	archive := pathIn(s.root, archiveDir)
	target := pathIn(s.root, real)
	if err := vacant(target); err != nil {
		return err
	}
	if err := os.Rename(pathIn(archive, real), target); err != nil {
		return err
	}
	if _, err := s.reconcileArchive(archive, nil); err != nil {
		slog.Warn("Could not update archive index", "path", archive, "error", err)
	}
	return nil
}

func (s *FileStore) ListArchived() ([]ArchiveEntry, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.reconcileArchive(pathIn(s.root, archiveDir), nil)
}

func readArchiveIndex(path string) ([]ArchiveEntry, bool) {
	data, err := os.ReadFile(path)
	if err != nil {
		if !errors.Is(err, fs.ErrNotExist) {
			slog.Warn("Could not read archive index", "path", path, "error", err)
		}
		return nil, true
	}
	var payload struct {
		Sessions []json.RawMessage `json:"sessions"`
	}
	if !isJSONObject(bytes.Trim(data, " \t\r\n")) || json.Unmarshal(data, &payload) != nil || payload.Sessions == nil {
		slog.Warn("Corrupted archive index, rebuilding", "path", path)
		return nil, true
	}
	entries := make([]ArchiveEntry, 0, len(payload.Sessions))
	for _, raw := range payload.Sessions {
		var entry ArchiveEntry
		if isJSONObject(raw) && json.Unmarshal(raw, &entry) == nil && validName(entry.ID) {
			if entry.Tags == nil {
				entry.Tags = []string{}
			}
			entries = append(entries, entry)
		}
	}
	return entries, len(entries) != len(payload.Sessions)
}

func (s *FileStore) reconcileArchive(root string, updates map[string]ArchiveEntry) ([]ArchiveEntry, error) {
	dirs, err := sessionDirs(root)
	if errors.Is(err, syscall.ENOTDIR) {
		return []ArchiveEntry{}, nil
	}
	if err != nil {
		return nil, err
	}
	path := pathIn(root, archiveIndex)
	old, dirty := readArchiveIndex(path)
	present := make(map[string]bool, len(dirs))
	for _, id := range dirs {
		present[id] = true
	}
	seen := make(map[string]bool, len(dirs))
	entries := make([]ArchiveEntry, 0, len(dirs))
	for _, entry := range old {
		id := entry.ID
		if !present[id] {
			id, err = diskName(root, id, fs.ModeDir)
			if err != nil {
				return nil, err
			}
		}
		if id == "" || seen[id] {
			dirty = true
			continue
		}
		if replacement, ok := updates[id]; ok {
			entry = replacement
			dirty = true
		} else if entry.ID != id {
			entry.ID = id
			dirty = true
		}
		seen[id] = true
		entries = append(entries, entry)
	}
	for _, id := range dirs {
		if seen[id] {
			continue
		}
		entry, ok := updates[id]
		if !ok {
			dir := pathIn(root, id)
			meta := valueMetadata(loadMetadata(dir))
			listed, err := isListed(dir, meta)
			if err != nil {
				return nil, err
			}
			if !listed {
				continue
			}
			entry = s.archiveEntry(root, id, meta, false)
		}
		entries = append(entries, entry)
		dirty = true
	}
	if dirty && (len(entries) > 0 || old != nil) {
		payload := struct {
			Sessions []ArchiveEntry `json:"sessions"`
		}{Sessions: entries}
		data, err := json.Marshal(payload)
		if err == nil {
			err = atomicWrite(path, data)
		}
		if err != nil {
			slog.Warn("Could not write archive index", "path", path, "error", err)
		}
	}
	return entries, nil
}

func (s *FileStore) archiveEntry(root, id string, meta Metadata, live bool) ArchiveEntry {
	name := meta.SessionName
	if name == nil || *name == "" {
		file, size, err := s.historySnapshot(root, id, live)
		if err == nil && file != nil {
			defer file.Close()
			name = firstUserTitle(func(yield func(json.RawMessage) bool) error {
				return scanHistory(file, size, yield)
			})
		} else {
			name = nil
		}
	}
	return ArchiveEntry{
		ID: id, Name: name, Workspace: meta.Workspace, TemplateName: meta.TemplateName,
		LastInteraction: meta.LastInteraction, Tags: append([]string{}, meta.Tags...),
		ModelID: meta.ModelID, ModelName: meta.ModelName, ProviderName: meta.ProviderName,
	}
}

func (*MemoryStore) Archive(id string, _ time.Time) error {
	return unsupportedArchive(id)
}

func (*MemoryStore) ArchiveBatch(ids []string, _ time.Time) []error {
	results := make([]error, len(ids))
	for i, id := range ids {
		results[i] = unsupportedArchive(id)
	}
	return results
}
