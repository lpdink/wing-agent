package storage

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"log/slog"
	"os"
	"time"

	"golang.org/x/sys/unix"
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

type archiveRevision struct {
	Device         uint64 `json:"device"`
	Inode          uint64 `json:"inode"`
	Change         int64  `json:"changed_ns"`
	MetadataChange int64  `json:"metadata_changed_ns,omitempty"`
}

type indexedArchiveEntry struct {
	ArchiveEntry
	Revision *archiveRevision `json:"_wing_revision,omitempty"`
}

func revisionAt(path string) (archiveRevision, error) {
	var info unix.Stat_t
	if err := unix.Lstat(path, &info); err != nil {
		return archiveRevision{}, err
	}
	return diskRevision(info), nil
}

func diskRevision(info unix.Stat_t) archiveRevision {
	return archiveRevision{Device: uint64(info.Dev), Inode: uint64(info.Ino), Change: info.Ctim.Nano()}
}

func archiveIndexRevision(dir string) (archiveRevision, error) {
	revision, err := revisionAt(dir)
	if err != nil {
		return revision, err
	}
	meta, err := revisionAt(pathIn(dir, metadataFile))
	if err != nil && !errors.Is(err, fs.ErrNotExist) {
		return revision, err
	}
	revision.MetadataChange = meta.Change
	return revision, nil
}

func (s *FileStore) ResolveArchivedID(id string) (string, error) {
	if err := ValidateSessionID(id); err != nil {
		return "", err
	}
	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	return s.resolveArchived(id)
}

func (s *FileStore) resolveArchived(id string) (string, error) {
	root := pathIn(s.root, archiveDir)
	directory, err := realDirectory(root)
	if err != nil || !directory {
		return "", err
	}
	return diskName(root, id, fs.ModeDir)
}

func (s *FileStore) LoadArchivedMetadata(id string) (*Metadata, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	real, err := s.resolveArchived(id)
	if err != nil || real == "" {
		return nil, err
	}
	return loadMetadata(pathIn(pathIn(s.root, archiveDir), real))
}

// LoadCanonicalArchivedMetadata reads metadata for an ID already obtained from
// ListArchived. It addresses that directory directly and returns nil when the
// directory or metadata has disappeared.
func (s *FileStore) LoadCanonicalArchivedMetadata(id string) (*Metadata, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	root := pathIn(s.root, archiveDir)
	directory, err := realDirectory(root)
	if err != nil || !directory {
		return nil, err
	}
	return loadMetadata(pathIn(root, id))
}

// Intent access errors can carry ErrRecoveryRequired to block a write safely
// without establishing that the history boundary itself is damaged.
type intentReadFailure struct{ error }

func (e intentReadFailure) Unwrap() error { return e.error }

func intentRecoveryError(err error) error {
	blocked := errors.Join(ErrRecoveryRequired, err)
	if err == nil || errors.Is(err, ErrInvalidRecord) {
		return blocked
	}
	return intentReadFailure{blocked}
}

// ArchiveRecoveryBlocked applies the same classification before and during a move.
func ArchiveRecoveryBlocked(pending bool, err error) bool {
	var unreadable intentReadFailure
	return !errors.Is(err, ErrMetadataUnavailable) && !errors.As(err, &unreadable) &&
		(pending || errors.Is(err, ErrInvalidRecord) || errors.Is(err, ErrRecoveryRequired))
}

// Archive moves a session directory intact. An index write failure is recoverable
// on the next listing because the moved directory is authoritative.
func (s *FileStore) Archive(id string, at time.Time) error {
	return s.ArchiveBatch([]string{id}, at)[0]
}

// ArchiveBatch moves each session independently and publishes the index once.
// Each returned error corresponds to the input ID at the same position.
func (s *FileStore) ArchiveBatch(ids []string, at time.Time) []error {
	var confirmed []historyBatch
	defer func() {
		for _, batch := range confirmed {
			s.recordAppend(batch)
		}
	}()
	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	results := make([]error, len(ids))
	updates := make(map[string]ArchiveEntry)
	archive := pathIn(s.root, archiveDir)
	at = at.Local().Truncate(time.Microsecond)
	layout := "2006-01-02T15:04:05"
	if at.Nanosecond() != 0 {
		layout += ".000000"
	}
	stamp := at.Format(layout)
	for i, id := range ids {
		var batch historyBatch
		entry, err := s.archiveOne(archive, id, stamp, &batch)
		if batch.bytes > 0 {
			confirmed = append(confirmed, batch)
		}
		if err == nil {
			updates[entry.ID] = entry
		} else if ArchiveRecoveryBlocked(false, err) {
			s.recordError("write_uncertain")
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

func (s *FileStore) archiveOne(archive, id, stamp string, confirmed *historyBatch) (ArchiveEntry, error) {
	if err := ValidateSessionID(id); err != nil {
		return ArchiveEntry{}, err
	}
	real, meta, err := s.moveToArchive(archive, id, confirmed)
	if err != nil {
		return ArchiveEntry{}, err
	}
	entry := s.archiveEntry(archive, real, valueMetadata(meta))
	entry.ArchivedAt = &stamp
	return entry, nil
}

func (s *FileStore) moveToArchive(archive, id string, confirmed *historyBatch) (string, *Metadata, error) {
	s.layout.Lock()
	defer s.layout.Unlock()
	real, err := diskName(s.root, id, fs.ModeDir)
	if err != nil {
		return "", nil, err
	}
	if real == "" {
		return "", nil, fmt.Errorf("live session %q: %w", id, fs.ErrNotExist)
	}
	live := pathIn(s.root, real)
	appendIntent, err := liveAppendIntent(live)
	if err != nil {
		return "", nil, intentRecoveryError(err)
	}
	if _, recovering, err := s.appendBoundary(real, live, appendIntent, true); err != nil || recovering {
		return "", nil, fmt.Errorf("%w before archiving %q", errors.Join(ErrRecoveryRequired, err), real)
	}
	intent, err := liveBindingState(live)
	if err != nil || (intent != nil && intent.staged) {
		return "", nil, fmt.Errorf("binding settlement before archiving %q: %w", real, intentRecoveryError(err))
	}
	meta, err := loadMetadata(live)
	if err != nil {
		return "", nil, err
	}
	if err := s.settleBinding(real, live, confirmed); err != nil {
		return "", nil, err
	}
	if err := mkdirDirectory(archive); err != nil {
		return "", nil, err
	}
	target := pathIn(archive, real)
	if err := vacant(target); err != nil {
		return "", nil, err
	}
	if err := os.Rename(live, target); err != nil {
		return "", nil, err
	}
	s.generation++
	s.archiveGeneration[real] = s.generation
	return real, meta, nil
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
	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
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
	source := pathIn(archive, real)
	if _, err := loadMetadata(source); err != nil {
		return err
	}
	cleanArchiveTemps(source)
	if err := restoreCompressedHistory(source); err != nil {
		s.recordArchiveCorruption(err)
		return err
	}
	s.layout.Lock()
	err = vacant(target)
	if err == nil {
		err = os.Rename(source, target)
	}
	s.layout.Unlock()
	if err != nil {
		return err
	}
	if err := unlinkIfPresent(archiveStage(archive, real)); err != nil {
		slog.Warn("Could not remove staged archive compression", "session_id", real, "error", err)
	}
	if _, err := s.reconcileArchive(archive, nil); err != nil {
		slog.Warn("Could not update archive index", "path", archive, "error", err)
	}
	return nil
}

func (s *FileStore) ListArchived() ([]ArchiveEntry, error) {
	s.archiveMu.Lock()
	defer s.archiveMu.Unlock()
	return s.reconcileArchive(pathIn(s.root, archiveDir), nil)
}

func readArchiveIndex(path string) ([]indexedArchiveEntry, time.Time, bool) {
	file, err := os.Open(path)
	if err != nil {
		if !errors.Is(err, fs.ErrNotExist) {
			slog.Warn("Could not open archive index", "path", path, "error", err)
		}
		return nil, time.Time{}, true
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		slog.Warn("Could not stat archive index", "path", path, "error", err)
		return nil, time.Time{}, true
	}
	data, err := io.ReadAll(file)
	var payload struct {
		Sessions []json.RawMessage `json:"sessions"`
	}
	if err != nil || json.Unmarshal(ReadObject(data), &payload) != nil || payload.Sessions == nil {
		slog.Warn("Corrupted archive index, rebuilding", "path", path)
		return nil, time.Time{}, true
	}
	entries := make([]indexedArchiveEntry, 0, len(payload.Sessions))
	for _, raw := range payload.Sessions {
		var entry struct {
			indexedArchiveEntry
			Tags json.RawMessage `json:"tags"`
		}
		if !isJSONObject(raw) || json.Unmarshal(raw, &entry) != nil || !validName(entry.ID) {
			continue
		}
		tags := []string{}
		if entry.Tags != nil {
			tags, err = diskStrings(entry.Tags)
			if err != nil {
				continue
			}
		}
		entry.ArchiveEntry.Tags = tags
		entries = append(entries, entry.indexedArchiveEntry)
	}
	return entries, info.ModTime(), len(entries) != len(payload.Sessions)
}

func (s *FileStore) reconcileArchive(root string, updates map[string]ArchiveEntry) ([]ArchiveEntry, error) {
	directory, err := realDirectory(root)
	if err != nil {
		return nil, err
	}
	if !directory {
		return []ArchiveEntry{}, nil
	}
	dirs, err := sessionDirs(root)
	if err != nil {
		return nil, err
	}
	path := pathIn(root, archiveIndex)
	old, publishedAt, dirty := readArchiveIndex(path)
	present := make(map[string]bool, len(dirs))
	for _, id := range dirs {
		present[id] = true
	}
	seen := make(map[string]bool, len(dirs))
	entries := make([]indexedArchiveEntry, 0, len(dirs))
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
		revision, err := archiveIndexRevision(pathIn(root, id))
		if err != nil {
			return nil, err
		}
		if replacement, ok := updates[id]; ok {
			entry = indexedArchiveEntry{ArchiveEntry: replacement, Revision: &revision}
			dirty = true
		} else if staleArchiveEntry(entry, revision, publishedAt, pathIn(root, id)) {
			// A restore and rearchive can both succeed while the same index
			// replacement keeps failing. Recover from the current directory.
			dirty = true
			continue
		} else {
			if entry.Revision == nil || *entry.Revision != revision || entry.ID != id {
				dirty = true
			}
			entry.ID = id
			entry.Revision = &revision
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
			snapshot, err := loadMetadata(dir)
			if err != nil {
				return nil, err
			}
			meta := valueMetadata(snapshot)
			listed, err := isListed(dir, meta)
			if err != nil {
				return nil, err
			}
			if !listed {
				continue
			}
			entry = s.archiveEntry(root, id, meta)
		}
		revision, err := archiveIndexRevision(pathIn(root, id))
		if err != nil {
			return nil, err
		}
		entries = append(entries, indexedArchiveEntry{ArchiveEntry: entry, Revision: &revision})
		dirty = true
	}
	if dirty && (len(entries) > 0 || old != nil) {
		payload := struct {
			Sessions []indexedArchiveEntry `json:"sessions"`
		}{Sessions: entries}
		data, err := json.Marshal(payload)
		if err == nil {
			err = s.writeArchiveIndex(path, data)
		}
		if err != nil {
			slog.Warn("Could not write archive index", "path", path, "error", err)
		}
	}
	result := make([]ArchiveEntry, len(entries))
	for i, entry := range entries {
		result[i] = entry.ArchiveEntry
	}
	return result, nil
}

func staleArchiveEntry(entry indexedArchiveEntry, revision archiveRevision, publishedAt time.Time, dir string) bool {
	previous := entry.Revision
	if previous != nil && *previous == revision {
		return false
	}
	// Publishing compressed history changes directory ctime without changing the archived snapshot.
	if info, _ := os.Lstat(pathIn(dir, historyGzip)); info != nil && info.Mode().IsRegular() {
		return previous != nil && (previous.Device != revision.Device || previous.Inode != revision.Inode ||
			previous.MetadataChange != revision.MetadataChange)
	}
	if previous != nil {
		return previous.Device != revision.Device || previous.Inode != revision.Inode || previous.Change != revision.Change
	}
	return revision.Change > publishedAt.UnixNano()
}

func (s *FileStore) archiveEntry(root, id string, meta Metadata) ArchiveEntry {
	name := meta.SessionName
	if name == nil || *name == "" {
		file, size, err := s.historySnapshot(root, id, nil)
		name = nil
		if err == nil && file != nil {
			defer file.Close()
			name = firstUserTitle(func(yield func(json.RawMessage) bool) error {
				err = scanHistorySnapshot(file, size, yield)
				return err
			})
		}
		if err != nil {
			s.recordArchiveCorruption(err)
			slog.Warn("Could not read archived history", "session_id", id, "error", err)
		}
	}
	modelID := meta.ModelID
	if modelID == nil && meta.Creation != nil {
		modelID = meta.Creation.ModelID
	}
	return ArchiveEntry{
		ID: id, Name: name, Workspace: meta.Workspace, TemplateName: meta.TemplateName,
		LastInteraction: meta.LastInteraction, Tags: append([]string{}, meta.Tags...),
		ModelID: modelID, ModelName: meta.ModelName, ProviderName: meta.ProviderName,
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
