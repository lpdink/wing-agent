package cacheledger

import (
	"bytes"
	"compress/zlib"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"io"
	"strconv"

	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

const headVersion byte = 1

// Python V6 stores the ordered segment keys and sparse file sources together
// as a version byte followed by compressed JSON.
type headSource struct {
	MTime *string `json:"mtime"`
	Path  string  `json:"path"`
	Size  *int64  `json:"size"`
}

func encodeHead(segments []cache.Segment) ([]byte, error) {
	keys := make([][2]string, len(segments))
	sources := make(map[int]headSource)
	for i, segment := range segments {
		keys[i] = [2]string{segment.Label, segment.SHA}
		if src := segment.Src; src != nil {
			sources[i] = headSource{Path: src.Path, MTime: src.MTime, Size: src.Size}
		}
	}
	var out bytes.Buffer
	out.WriteByte(headVersion)
	writer, err := zlib.NewWriterLevel(&out, zlib.BestSpeed)
	if err != nil {
		return nil, err
	}
	encoder := json.NewEncoder(writer)
	encoder.SetEscapeHTML(false)
	err = encoder.Encode([2]any{keys, sources})
	err = errors.Join(err, writer.Close())
	return out.Bytes(), err
}

func decodeHead(blob []byte, fingerprint string) ([]cache.Segment, error) {
	if len(blob) == 0 || blob[0] != headVersion {
		return nil, errors.New("unknown cache snapshot format")
	}
	reader, err := zlib.NewReader(bytes.NewReader(blob[1:]))
	if err != nil {
		return nil, err
	}
	defer func() { _ = reader.Close() }()
	decoder := json.NewDecoder(reader)
	var sections []json.RawMessage
	if err := decoder.Decode(&sections); err != nil {
		return nil, err
	}
	if err := decoder.Decode(new(json.RawMessage)); err != io.EOF || len(sections) != 2 {
		return nil, errors.New("invalid cache snapshot shape")
	}
	var keys [][]*string
	var sources map[string]json.RawMessage
	if json.Unmarshal(sections[0], &keys) != nil || len(keys) == 0 ||
		json.Unmarshal(sections[1], &sources) != nil || sources == nil {
		return nil, errors.New("invalid cache snapshot keys or sources")
	}
	segments := make([]cache.Segment, len(keys))
	for i, key := range keys {
		if len(key) != 2 || key[0] == nil || key[1] == nil {
			return nil, errors.New("invalid cache segment key")
		}
		segments[i].Label, segments[i].SHA = *key[0], *key[1]
	}
	for rawIndex, rawSource := range sources {
		index, err := strconv.Atoi(rawIndex)
		if err != nil || index < 0 || index >= len(segments) {
			return nil, errors.New("invalid cache segment source index")
		}
		source, err := decodeSource(rawSource)
		if err != nil {
			return nil, err
		}
		segments[index].Src = source
	}
	if cache.Fingerprint(segments) != fingerprint {
		return nil, errors.New("cache snapshot fingerprint mismatch")
	}
	return segments, nil
}

func decodeSource(raw json.RawMessage) (*cache.Source, error) {
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil {
		return nil, err
	}
	var path *string
	source := new(cache.Source)
	if json.Unmarshal(fields["path"], &path) != nil || path == nil ||
		json.Unmarshal(fields["mtime"], &source.MTime) != nil ||
		json.Unmarshal(fields["size"], &source.Size) != nil {
		return nil, errors.New("invalid cache segment source")
	}
	source.Path = *path
	return source, nil
}

func lookupHead(ctx context.Context, q *sqlite.Queries, id, fingerprint string) ([]byte, error) {
	var raw any
	err := q.QueryRowContext(ctx, `SELECT segments FROM cache_head WHERE session_id = ? AND fp = ?`, id, fingerprint).Scan(&raw)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	blob, _ := raw.([]byte)
	return blob, err
}

func saveHead(ctx context.Context, q *sqlite.Queries, id, fingerprint string, blob []byte) error {
	_, err := q.ExecContext(ctx, `
INSERT INTO cache_head (session_id, fp, segments) VALUES (?, ?, ?)
ON CONFLICT (session_id) DO UPDATE SET fp = excluded.fp, segments = excluded.segments
WHERE cache_head.fp <> excluded.fp OR cache_head.segments <> excluded.segments`, id, fingerprint, blob)
	return err
}
