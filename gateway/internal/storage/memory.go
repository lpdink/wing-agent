package storage

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"sort"
	"sync"
)

// MemoryStore keeps the same record boundaries and name rules in memory.
type MemoryStore struct {
	mu       sync.Mutex
	sessions map[string]*memorySession
}

type memorySession struct {
	metadata  []byte
	logOpened bool
	records   []json.RawMessage
	aux       map[string]json.RawMessage
	media     map[string][]byte
	files     map[string][]byte
}

func NewMemory() *MemoryStore {
	return &MemoryStore{sessions: make(map[string]*memorySession)}
}

func (*MemoryStore) Name() string     { return "memory" }
func (*MemoryStore) Durable() bool    { return false }
func (*MemoryStore) Archivable() bool { return false }

func (s *MemoryStore) session(id string) *memorySession {
	if session := s.sessions[id]; session != nil {
		return session
	}
	session := &memorySession{}
	s.sessions[id] = session
	return session
}

func (*MemoryStore) ClaimID(id string) (string, error) {
	if err := ValidateSessionID(id); err != nil {
		return "", err
	}
	return id, nil
}

func (s *MemoryStore) ResolveID(id string) (string, error) {
	if err := ValidateSessionID(id); err != nil {
		return "", err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if session := s.sessions[id]; session != nil && (session.logOpened || session.metadata != nil) {
		return id, nil
	}
	return "", nil
}

func (s *MemoryStore) Exists(id string) (bool, error) {
	if err := ValidateSessionID(id); err != nil {
		return false, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	session := s.sessions[id]
	return session != nil && (session.metadata != nil || len(session.records) > 0), nil
}

func (s *MemoryStore) LoadMetadata(id string) (*Metadata, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	session := s.sessions[id]
	if session == nil || session.metadata == nil {
		return nil, nil
	}
	meta, err := decodeMetadata(session.metadata)
	return &meta, err
}

func (s *MemoryStore) SaveMetadata(id string, meta Metadata) error {
	if err := ValidateSessionID(id); err != nil {
		return err
	}
	data, err := encodeMetadata(meta)
	if err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	session := s.sessions[id]
	if string(data) == "{}" && (session == nil || session.metadata == nil) {
		return nil
	}
	s.session(id).metadata = data
	return nil
}

func (s *MemoryStore) OpenLog(id string) (MessageLog, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	session := s.session(id)
	session.logOpened = true
	return &memoryLog{store: s, session: session}, nil
}

func (s *MemoryStore) RequiresRecovery(id string) (bool, error) {
	return false, ValidateSessionID(id)
}

func (s *MemoryStore) ListSummaries() ([]Summary, error) {
	return s.ReadSummaries(context.Background(), nil)
}

func (s *MemoryStore) ReadSummariesForIDs(ids []string) ([]Summary, error) {
	if len(ids) == 0 {
		return []Summary{}, nil
	}
	return s.ReadSummaries(context.Background(), ids)
}

// ReadSummaries reads all sessions for a nil selection, or only the exact
// session keys in a non-nil selection.
func (s *MemoryStore) ReadSummaries(ctx context.Context, ids []string) ([]Summary, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if ids == nil {
		s.mu.Lock()
		ids = make([]string, 0, len(s.sessions))
		for id := range s.sessions {
			ids = append(ids, id)
		}
		s.mu.Unlock()
		sort.Strings(ids)
	}
	seen := make(map[string]bool, len(ids))
	summaries := make([]Summary, 0, len(ids))
	for _, id := range ids {
		if seen[id] {
			continue
		}
		seen[id] = true
		item, err := s.readSummary(ctx, id)
		if err != nil {
			return nil, err
		}
		if item != nil {
			summaries = append(summaries, *item)
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return summaries, nil
}

func (s *MemoryStore) IsListedSession(id string) (bool, error) {
	meta, records, err := s.summaryData(id)
	return len(meta.Tags) != 0 || (meta.SessionName != nil && *meta.SessionName != "") || len(records) != 0, err
}

func (s *MemoryStore) ReadSummary(id string) (*Summary, error) {
	return s.readSummary(context.Background(), id)
}

func (s *MemoryStore) readSummary(ctx context.Context, id string) (*Summary, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	meta, records, err := s.summaryData(id)
	if err != nil || (len(meta.Tags) == 0 && (meta.SessionName == nil || *meta.SessionName == "") && len(records) == 0) {
		return nil, err
	}
	summary := &Summary{ID: id, Metadata: meta}
	if meta.SessionName == nil || *meta.SessionName == "" {
		summary.FirstUserMessage = firstUserTitle(func(yield func(json.RawMessage) bool) error {
			for _, record := range records {
				if err := ctx.Err(); err != nil {
					return err
				}
				if !yield(record) {
					break
				}
			}
			return nil
		})
	}
	return summary, nil
}

func (s *MemoryStore) summaryData(id string) (Metadata, []json.RawMessage, error) {
	if err := ValidateSessionID(id); err != nil {
		return Metadata{}, nil, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	session := s.sessions[id]
	if session == nil {
		return Metadata{}, nil, nil
	}
	var meta Metadata
	var err error
	if session.metadata != nil {
		meta, err = decodeMetadata(session.metadata)
	}
	return meta, session.records, err
}

func (*MemoryStore) ResolveArchivedID(id string) (string, error) {
	return "", ValidateSessionID(id)
}

func (*MemoryStore) LoadArchivedMetadata(id string) (*Metadata, error) {
	return nil, ValidateSessionID(id)
}

func (*MemoryStore) ListArchived() ([]ArchiveEntry, error) {
	return nil, ErrArchiveUnsupported
}

func (*MemoryStore) Unarchive(id string) error {
	return unsupportedArchive(id)
}

func unsupportedArchive(id string) error {
	if err := ValidateSessionID(id); err != nil {
		return err
	}
	return ErrArchiveUnsupported
}

func (s *MemoryStore) WriteMedia(id, mediaID string, data []byte) error {
	if err := ValidateSessionID(id); err != nil {
		return err
	}
	if err := ValidateMediaID(mediaID); err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	session := s.sessions[id]
	if session != nil {
		if _, exists := session.media[mediaID]; exists {
			return nil
		}
	}
	if err := checkMediaContent(mediaID, data); err != nil {
		return err
	}
	session = s.session(id)
	if session.media == nil {
		session.media = make(map[string][]byte)
	}
	session.media[mediaID] = append([]byte{}, data...)
	return nil
}

func (s *MemoryStore) ReadMedia(id, mediaID string) ([]byte, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	if err := ValidateMediaID(mediaID); err != nil {
		return nil, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if session := s.sessions[id]; session != nil {
		return bytes.Clone(session.media[mediaID]), nil
	}
	return nil, nil
}

func (s *MemoryStore) MediaExists(id, mediaID string) (bool, error) {
	if err := ValidateSessionID(id); err != nil {
		return false, err
	}
	if err := ValidateMediaID(mediaID); err != nil {
		return false, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if session := s.sessions[id]; session != nil {
		_, exists := session.media[mediaID]
		return exists, nil
	}
	return false, nil
}

func (*MemoryStore) MediaPath(id, mediaID string) (string, error) {
	if err := ValidateSessionID(id); err != nil {
		return "", err
	}
	return "", ValidateMediaID(mediaID)
}

func (s *MemoryStore) WriteFile(id, name string, data []byte) (FileRef, error) {
	if err := ValidateSessionID(id); err != nil {
		return FileRef{}, err
	}
	if err := ValidateFileName(name); err != nil {
		return FileRef{}, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	session := s.session(id)
	if session.files == nil {
		session.files = make(map[string][]byte)
	}
	candidate := name
	for index := 2; ; index++ {
		existing, found := session.files[candidate]
		if !found {
			session.files[candidate] = bytes.Clone(data)
		}
		if !found || bytes.Equal(existing, data) {
			return FileRef{Name: candidate, Bytes: len(data)}, nil
		}
		var err error
		candidate, err = suffixedName(name, index)
		if err != nil {
			return FileRef{}, err
		}
	}
}

type memoryLog struct {
	store   *MemoryStore
	session *memorySession
	sealed  bool // guarded by store.mu
}

func (l *memoryLog) Seal() {
	l.store.mu.Lock()
	defer l.store.mu.Unlock()
	l.sealed = true
}

func (l *memoryLog) Scan(yield func(json.RawMessage) bool) error {
	l.store.mu.Lock()
	records := l.session.records
	l.store.mu.Unlock()
	for _, raw := range records {
		if !yield(bytes.Clone(raw)) {
			break
		}
	}
	return nil
}

func (l *memoryLog) AppendBatch(records []json.RawMessage) (WriteResult, error) {
	if len(records) == 0 {
		return Committed, nil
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
	l.session.records = append(l.session.records, prepared...)
	return Committed, nil
}

func (l *memoryLog) ReadAux(key string) (json.RawMessage, error) {
	name, err := auxName(key)
	if err != nil {
		return nil, err
	}
	l.store.mu.Lock()
	defer l.store.mu.Unlock()
	return bytes.Clone(l.session.aux[name]), nil
}

func (l *memoryLog) WriteAux(key string, data json.RawMessage) error {
	name, err := auxName(key)
	if err != nil {
		return err
	}
	if !validAux(data) {
		return fmt.Errorf("auxiliary file %q: %w", key, ErrInvalidRecord)
	}
	l.store.mu.Lock()
	defer l.store.mu.Unlock()
	if l.sealed {
		return ErrSealed
	}
	if l.session.aux == nil {
		l.session.aux = make(map[string]json.RawMessage)
	}
	l.session.aux[name] = bytes.Clone(data)
	return nil
}

func (l *memoryLog) DeleteAux(key string) error {
	name, err := auxName(key)
	if err != nil {
		return err
	}
	l.store.mu.Lock()
	defer l.store.mu.Unlock()
	if l.sealed {
		return ErrSealed
	}
	delete(l.session.aux, name)
	return nil
}
