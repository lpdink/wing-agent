package storage

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"log/slog"
	"os"
	"strings"
	"time"
)

const forkStagePrefix = ".wing-fork-"

// ForkContent contains the complete initial state of a branch. Media is best effort.
type ForkContent struct {
	ToolSnapshot json.RawMessage
	Metadata     Metadata
	Records      []json.RawMessage
	Media        map[string][]byte
}

// ForkStage owns an unpublished branch. The caller serializes its calls and
// calls Discard on every exit. A successful Publish transfers ownership to the
// backend and returns a writable log for the final ID.
type ForkStage interface {
	Publish(context.Context, string) (MessageLog, error)
	Discard()
}

func (s *FileStore) StageFork(ctx context.Context, content ForkContent) (ForkStage, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := os.MkdirAll(s.root, 0o777); err != nil {
		return nil, err
	}
	s.cleanForkStages.Do(s.removeAbandonedForks)
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	dir, err := os.MkdirTemp(s.root, forkStagePrefix)
	if err != nil {
		return nil, err
	}
	stage := &fileForkStage{store: s, dir: dir}
	if err := s.writeFork(ctx, dir, content, &stage.history); err != nil {
		stage.Discard()
		return nil, err
	}
	return stage, nil
}

func (s *FileStore) writeFork(ctx context.Context, dir string, content ForkContent, batch *historyBatch) error {
	started := time.Now()
	lines, err := prepareRecordsContext(ctx, content.Records)
	if err != nil {
		return err
	}
	if len(lines) != 0 {
		err = publishFile(pathIn(dir, historyFile), func(file *os.File) error {
			return s.writeHistoryRecords(ctx, file, lines, batch)
		}, func(file *os.File) error {
			if err := ctx.Err(); err != nil {
				return err
			}
			if err := s.syncHistory(file); err != nil {
				return err
			}
			return ctx.Err()
		})
		if err != nil {
			return fmt.Errorf("stage fork history: %w", err)
		}
		batch.elapsed = time.Since(started)
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	meta, err := encodeMetadata(content.Metadata)
	if err != nil {
		return err
	}
	if err := atomicWrite(pathIn(dir, metadataFile), meta); err != nil {
		return fmt.Errorf("stage fork metadata: %w", err)
	}
	if content.ToolSnapshot != nil {
		if err := atomicWrite(pathIn(dir, content.Metadata.toolSlot()+".json"), content.ToolSnapshot); err != nil {
			return err
		}
	}
	media := pathIn(dir, mediaDir)
	for id, data := range content.Media {
		if err := ctx.Err(); err != nil {
			return err
		}
		err := forkMedia(id, data)
		if err == nil {
			err = atomicWrite(pathIn(media, id), data)
		}
		if err != nil {
			slog.WarnContext(ctx, "Could not copy fork media", "media_id", id, "error", err)
		}
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if len(content.Media) != 0 {
		if err := syncDirectory(media); err != nil && !errors.Is(err, fs.ErrNotExist) {
			slog.WarnContext(ctx, "Could not sync fork media directory", "error", err)
		}
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := syncDirectory(dir); err != nil {
		return fmt.Errorf("sync fork stage: %w", err)
	}
	return ctx.Err()
}

// One gateway writes a session root. The first stage in a FileStore's lifetime
// can remove leftovers before any stages owned by this store are created.
func (s *FileStore) removeAbandonedForks() {
	entries, err := os.ReadDir(s.root)
	if err != nil {
		slog.Warn("Could not inspect abandoned fork stages", "error", err)
		return
	}
	for _, entry := range entries {
		if entry.IsDir() && strings.HasPrefix(entry.Name(), forkStagePrefix) {
			removeForkDirectory(pathIn(s.root, entry.Name()))
		}
	}
}

type fileForkStage struct {
	history historyBatch
	store   *FileStore
	dir     string
}

func (stage *fileForkStage) Publish(ctx context.Context, id string) (MessageLog, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	if stage.dir == "" {
		return nil, fs.ErrClosed
	}
	s := stage.store
	defer func() {
		if stage.dir == "" {
			s.recordAppend(stage.history)
		}
	}()
	s.layout.Lock()
	defer s.layout.Unlock()
	archived, err := s.resolveArchived(id)
	if err != nil {
		return nil, err
	}
	if _, recovering := s.appendPublish.Load(id); archived != "" || recovering {
		return nil, fmt.Errorf("publish fork %q: %w", id, fs.ErrExist)
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := renameForkNoReplace(stage.dir, pathIn(s.root, id)); err != nil {
		return nil, fmt.Errorf("publish fork %q: %w", id, err)
	}
	stage.dir = ""
	if err := syncDirectory(s.root); err != nil {
		slog.WarnContext(ctx, "Could not sync published fork directory", "session_id", id, "error", err)
	}
	return &fileLog{store: s, id: id, generation: s.generation}, nil
}

func (stage *fileForkStage) Discard() {
	if stage.dir != "" {
		removeForkDirectory(stage.dir)
		stage.dir = ""
	}
}

func removeForkDirectory(dir string) {
	if err := os.RemoveAll(dir); err != nil {
		slog.Warn("Could not remove fork stage", "path", dir, "error", err)
	}
}

func forkMedia(id string, data []byte) error {
	if err := ValidateMediaID(id); err != nil {
		return err
	}
	return checkMediaContent(id, data)
}

func (s *MemoryStore) StageFork(ctx context.Context, content ForkContent) (ForkStage, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	records, err := prepareRecordsContext(ctx, content.Records)
	if err != nil {
		return nil, err
	}
	meta, err := encodeMetadata(content.Metadata)
	if err != nil {
		return nil, err
	}
	media := make(map[string][]byte, len(content.Media))
	for id, data := range content.Media {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if err := forkMedia(id, data); err != nil {
			slog.WarnContext(ctx, "Could not copy fork media", "media_id", id, "error", err)
			continue
		}
		media[id] = bytes.Clone(data)
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	session := &memorySession{metadata: meta, logOpened: true, records: records, media: media}
	if content.ToolSnapshot != nil {
		session.aux = map[string]json.RawMessage{content.Metadata.toolSlot() + ".json": bytes.Clone(content.ToolSnapshot)}
	}
	return &memoryForkStage{store: s, session: session}, nil
}

type memoryForkStage struct {
	store   *MemoryStore
	session *memorySession
}

func (stage *memoryForkStage) Publish(ctx context.Context, id string) (MessageLog, error) {
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	if stage.session == nil {
		return nil, fs.ErrClosed
	}
	s := stage.store
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.sessions[id] != nil {
		return nil, fmt.Errorf("publish fork %q: %w", id, fs.ErrExist)
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	session := stage.session
	s.sessions[id] = session
	stage.session = nil
	return &memoryLog{store: s, session: session}, nil
}

func (stage *memoryForkStage) Discard() { stage.session = nil }
