package storage

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"maps"
	"os"
	"slices"
	"strings"
	"syscall"
)

// ErrSessionSummaryRead marks an I/O failure in an existing session entry.
var ErrSessionSummaryRead = errors.New("could not read session summary")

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
			Sender  string            `json:"sender"`
		}
		if json.Unmarshal(raw, &record) != nil || record.Role != "user" {
			return true
		}
		switch record.Sender {
		case "wake", "system", "compaction", "mixed":
			return true
		}
		if title = TitleLine(record.Content); title != nil {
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

// TitleLine takes the first nonblank line, collapses whitespace and caps its length.
func TitleLine(content string) *string {
	for line := range strings.FieldsFuncSeq(content, func(r rune) bool {
		return strings.ContainsRune("\n\r\v\f\x1c\x1d\x1e\u0085\u2028\u2029", r)
	}) {
		text := strings.Join(strings.Fields(line), " ")
		if text != "" {
			runes := []rune(text)
			title := string(runes[:min(100, len(runes))])
			return &title
		}
	}
	return nil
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
	return s.liveHistoryExists(id, dir)
}

func liveHistoryExists(dir string) (bool, error) {
	intent, err := liveBindingState(dir)
	if err != nil || (intent != nil && intent.staged && intent.previousSize == noPreviousHistory) {
		return false, err
	}
	appendIntent, err := liveAppendIntent(dir)
	if err != nil || (appendIntent != nil && !appendIntent.Confirmed && appendIntent.PreviousSize == noPreviousHistory) {
		return false, err
	}
	history, err := stat(pathIn(dir, historyFile))
	if err == nil && history == nil && intent == nil && appendIntent == nil {
		history, err = stat(pathIn(dir, historyGzip))
	}
	return history != nil, err
}

func (s *FileStore) liveHistoryExists(id, dir string) (bool, error) {
	if offset, pending := s.appendPublish.Load(id); pending && offset.(int64) == noPreviousHistory {
		return false, nil
	}
	state, err := liveAppendIntent(dir)
	if err != nil {
		return false, errors.Join(ErrRecoveryRequired, err)
	}
	if _, _, err := s.appendBoundary(id, dir, state, true); err != nil {
		return false, err
	}
	return liveHistoryExists(dir)
}

func isListed(dir string, meta Metadata) (bool, error) {
	if len(meta.Tags) != 0 || (meta.SessionName != nil && *meta.SessionName != "") {
		return true, nil
	}
	return liveHistoryExists(dir)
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
	if meta := loadMetadata(dir); meta != nil && (len(meta.Tags) != 0 || (meta.SessionName != nil && *meta.SessionName != "")) {
		return true, nil
	}
	return s.liveHistoryExists(id, dir)
}

func valueMetadata(meta *Metadata) Metadata {
	if meta == nil {
		return Metadata{}
	}
	return *meta
}

func (s *FileStore) ListSummaries() ([]Summary, error) {
	return s.ReadSummaries(context.Background(), nil)
}

// ReadSummariesForIDs matches the stored spelling of each requested ID.
func (s *FileStore) ReadSummariesForIDs(ids []string) ([]Summary, error) {
	if len(ids) == 0 {
		return []Summary{}, nil
	}
	return s.ReadSummaries(context.Background(), ids)
}

// ReadSummary looks up the session by its exact directory spelling.
func (s *FileStore) ReadSummary(id string) (*Summary, error) {
	rows, err := s.ReadSummaries(context.Background(), []string{id})
	if len(rows) == 0 || err != nil {
		return nil, err
	}
	return &rows[0], nil
}

// ReadSummaries reads all sessions for a nil selection, or only the exact
// directory keys in a non-nil selection. Unavailable entries are skipped.
func (s *FileStore) ReadSummaries(ctx context.Context, ids []string) ([]Summary, error) {
	return s.readSummaries(ctx, ids, false)
}

// CatalogSummaries also includes empty sessions with a creation record.
func (s *FileStore) CatalogSummaries(ctx context.Context) ([]Summary, error) {
	return s.readSummaries(ctx, nil, true)
}

func (s *FileStore) readSummaries(ctx context.Context, ids []string, catalog bool) ([]Summary, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	var selection map[string]struct{}
	if ids != nil {
		selection = make(map[string]struct{}, len(ids))
		for _, id := range ids {
			if err := ValidateSessionID(id); err != nil {
				return nil, err
			}
			selection[id] = struct{}{}
		}
		if len(selection) == 0 {
			return []Summary{}, nil
		}
	}
	rootInfo, err := os.Stat(s.root)
	if errors.Is(err, fs.ErrNotExist) || (err == nil && !rootInfo.IsDir()) {
		return []Summary{}, ctx.Err()
	}
	if err != nil {
		return nil, err
	}
	root, err := os.OpenRoot(s.root)
	if err != nil {
		// OpenRoot does not preserve ENOTDIR when the leaf changed type.
		if now, statErr := os.Stat(s.root); errors.Is(statErr, fs.ErrNotExist) || (statErr == nil && !now.IsDir()) {
			return []Summary{}, ctx.Err()
		}
		return nil, err
	}
	defer root.Close()
	entries, err := summaryDirectories(ctx, root, selection)
	if err != nil {
		return nil, err
	}
	rows := make([]Summary, 0, len(entries))
	for _, id := range slices.Sorted(maps.Keys(entries)) {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		row, err := s.readSummary(ctx, root, id, entries[id], catalog)
		if errors.Is(err, fs.ErrNotExist) {
			continue
		}
		if err != nil {
			return nil, fmt.Errorf("%w %q: %w", ErrSessionSummaryRead, id, err)
		}
		if row != nil {
			rows = append(rows, *row)
		}
	}
	if len(rows) == 0 {
		return rows, ctx.Err()
	}
	// A directory handle pins the data, but its name can change while we
	// read. Compare a fresh exact enumeration before publishing old keys.
	current, err := summaryDirectories(ctx, root, selection)
	if err != nil {
		return nil, err
	}
	pinnedRoot, err := root.Stat(".")
	if err != nil {
		return nil, err
	}
	currentRoot, err := os.Stat(s.root)
	if errors.Is(err, fs.ErrNotExist) {
		return []Summary{}, ctx.Err()
	}
	if err != nil {
		return nil, err
	}
	if !os.SameFile(pinnedRoot, currentRoot) {
		return []Summary{}, ctx.Err()
	}
	rows = slices.DeleteFunc(rows, func(row Summary) bool {
		entry := current[row.ID]
		return entry == nil || !os.SameFile(entries[row.ID], entry)
	})
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return rows, nil
}

func summaryDirectories(ctx context.Context, root *os.Root, selection map[string]struct{}) (map[string]fs.FileInfo, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	dir, err := root.Open(".")
	if err != nil {
		return nil, err
	}
	defer dir.Close()
	entries := make(map[string]fs.FileInfo)
	for {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		batch, err := dir.Readdirnames(128)
		if err != nil && !errors.Is(err, io.EOF) {
			return nil, err
		}
		for _, id := range batch {
			if _, selected := selection[id]; selection != nil && !selected {
				continue
			}
			if !validName(id) {
				continue
			}
			if err := ctx.Err(); err != nil {
				return nil, err
			}
			info, err := root.Lstat(id)
			if errors.Is(err, fs.ErrNotExist) {
				continue
			}
			if err != nil {
				return nil, fmt.Errorf("%w %q: %w", ErrSessionSummaryRead, id, err)
			}
			if info.IsDir() {
				entries[id] = info
			}
		}
		if errors.Is(err, io.EOF) || (selection != nil && len(entries) == len(selection)) {
			return entries, ctx.Err()
		}
	}
}

func (s *FileStore) readSummary(ctx context.Context, root *os.Root, id string, entry fs.FileInfo, catalog bool) (*Summary, error) {
	s.layout.RLock()
	unlock := s.lockCanonical(id)
	summary, file, size, err := s.summarySnapshot(ctx, root, id, entry, catalog)
	unlock()
	if file != nil {
		defer file.Close()
		summary.FirstUserMessage = firstUserTitle(func(yield func(json.RawMessage) bool) error {
			err = scanHistorySnapshot(summaryReader{ctx, file}, size, yield)
			return err
		})
		if errors.Is(err, ErrArchiveCorrupt) {
			err = nil
		}
	}
	if cancelErr := ctx.Err(); cancelErr != nil {
		return nil, cancelErr
	}
	return summary, err
}

func (s *FileStore) summarySnapshot(ctx context.Context, root *os.Root, id string, entry fs.FileInfo, catalog bool) (*Summary, *os.File, int64, error) {
	if err := ctx.Err(); err != nil {
		return nil, nil, 0, err
	}
	dir, err := root.OpenRoot(id)
	if err != nil {
		current, statErr := root.Lstat(id)
		if errors.Is(statErr, fs.ErrNotExist) || (statErr == nil && !os.SameFile(entry, current)) {
			return nil, nil, 0, nil
		}
		return nil, nil, 0, err
	}
	defer dir.Close()
	info, err := dir.Stat(".")
	if err != nil || !os.SameFile(entry, info) {
		return nil, nil, 0, err
	}
	data, err := readSummaryMetadata(ctx, dir)
	if err := ctx.Err(); err != nil {
		return nil, nil, 0, err
	}
	if err != nil && !errors.Is(err, fs.ErrNotExist) {
		return nil, nil, 0, err
	}
	meta := valueMetadata(metadataFromRead(pathIn(dir.Name(), metadataFile), data, err))
	appendIntent, err := readAppendIntent(dir.OpenFile)
	if err != nil {
		return nil, nil, 0, nil
	}
	offset, recovering, err := s.appendBoundary(id, dir.Name(), appendIntent, true)
	if err != nil {
		return nil, nil, 0, nil
	}
	intent, err := readBindingState(dir.Lstat, dir.OpenFile)
	if err != nil {
		return nil, nil, 0, nil // an unreadable intent cannot establish a history boundary
	}
	if err := s.confirmBindingRead(id, dir.Name(), intent); err != nil {
		return nil, nil, 0, nil // a publication without confirmed durability cannot be listed
	}
	if intent != nil && intent.staged {
		offset, recovering = intent.previousSize, true
	}
	if catalog && meta.Creation != nil {
		return &Summary{ID: id, Metadata: meta}, nil, 0, nil
	}
	if len(meta.Tags) == 0 && (meta.SessionName == nil || *meta.SessionName == "") {
		if recovering && offset == noPreviousHistory {
			return nil, nil, 0, nil
		}
		name := historyFile
		history, err := dir.Lstat(name)
		if errors.Is(err, fs.ErrNotExist) && !recovering {
			name = historyGzip
			history, err = dir.Lstat(name)
		}
		if err != nil {
			return nil, nil, 0, err
		}
		if history.Mode()&fs.ModeSymlink != 0 {
			if _, err := dir.Stat(name); err != nil {
				if errors.Is(err, fs.ErrNotExist) || errors.Is(err, syscall.ELOOP) {
					return nil, nil, 0, nil
				}
				return nil, nil, 0, err
			}
		}
	}
	summary := &Summary{ID: id, Metadata: meta}
	if meta.SessionName != nil && *meta.SessionName != "" {
		return summary, nil, 0, nil
	}
	file, size, err := s.openHistorySnapshot(id, offset, recovering, func() (*os.File, error) {
		return dir.OpenFile(historyFile, os.O_RDONLY|syscall.O_NONBLOCK, 0)
	})
	if err != nil {
		return summary, nil, 0, err
	}
	if file == nil && !recovering {
		file, size, err = compressedHistorySnapshot(func() (*os.File, error) {
			return dir.OpenFile(historyGzip, os.O_RDONLY|syscall.O_NONBLOCK|syscall.O_NOFOLLOW, 0)
		})
	}
	return summary, file, size, err
}

func readSummaryMetadata(ctx context.Context, dir *os.Root) ([]byte, error) {
	file, err := dir.OpenFile(metadataFile, os.O_RDONLY|syscall.O_NONBLOCK, 0)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		return nil, err
	}
	if !info.Mode().IsRegular() {
		return nil, fs.ErrInvalid
	}
	return io.ReadAll(summaryReader{ctx, file})
}

type summaryReader struct {
	ctx context.Context
	io.Reader
}

func (r summaryReader) Read(data []byte) (int, error) {
	if err := r.ctx.Err(); err != nil {
		return 0, err
	}
	return r.Reader.Read(data)
}
