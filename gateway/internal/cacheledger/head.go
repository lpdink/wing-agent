package cacheledger

import (
	"bufio"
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

// Schema V6 stores the ordered segment keys and sparse file sources together
// as a version byte followed by compressed JSON.
type headSource struct {
	MTime *string `json:"mtime"`
	Path  string  `json:"path"`
	Size  *int64  `json:"size"`
}

const snapshotChunkSize = 32 << 10

type snapshotWriter struct {
	ctx context.Context
	out io.Writer
}

func (w snapshotWriter) Write(data []byte) (int, error) {
	written := 0
	for written < len(data) {
		if err := w.ctx.Err(); err != nil {
			return written, err
		}
		end := min(len(data), written+snapshotChunkSize)
		n, err := w.out.Write(data[written:end])
		written += n
		if err != nil {
			return written, err
		}
		if written < end {
			return written, io.ErrShortWrite
		}
	}
	return written, nil
}

type snapshotReader struct {
	ctx context.Context
	in  io.Reader
}

func (r snapshotReader) Read(dst []byte) (int, error) {
	if err := r.ctx.Err(); err != nil {
		return 0, err
	}
	return r.in.Read(dst[:min(len(dst), snapshotChunkSize)])
}

func encodeHead(ctx context.Context, segments []cache.Segment) ([]byte, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	var out bytes.Buffer
	out.WriteByte(headVersion)
	compressor, err := zlib.NewWriterLevel(&out, zlib.BestSpeed)
	if err != nil {
		return nil, err
	}
	// The encoder writes individual elements, so cancellation can also stop
	// JSON encoding before committing to the rest of the snapshot.
	writer := bufio.NewWriterSize(snapshotWriter{ctx, compressor}, snapshotChunkSize)
	encoder := json.NewEncoder(writer)
	encoder.SetEscapeHTML(false)
	_, _ = writer.WriteString("[[")
	for i, segment := range segments {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if i > 0 {
			_ = writer.WriteByte(',')
		}
		if err := encoder.Encode([2]string{segment.Label, segment.SHA}); err != nil {
			return nil, err
		}
	}
	_, _ = writer.WriteString("],{")
	separator := ""
	for i, segment := range segments {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if src := segment.Src; src != nil {
			_, _ = writer.WriteString(separator + strconv.Quote(strconv.Itoa(i)) + ":")
			if err := encoder.Encode(headSource{Path: src.Path, MTime: src.MTime, Size: src.Size}); err != nil {
				return nil, err
			}
			separator = ","
		}
	}
	_, _ = writer.WriteString("}]")
	if err := writer.Flush(); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := compressor.Close(); err != nil {
		return nil, err
	}
	return out.Bytes(), ctx.Err()
}

func decodeHead(ctx context.Context, blob []byte, fingerprint string) ([]cache.Segment, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if len(blob) == 0 || blob[0] != headVersion {
		return nil, errors.New("unknown cache snapshot format")
	}
	reader, err := zlib.NewReader(bytes.NewReader(blob[1:]))
	if err != nil {
		return nil, err
	}
	defer func() { _ = reader.Close() }()
	decoder := json.NewDecoder(snapshotReader{ctx, reader})
	if err := expectHeadDelims(decoder, "[["); err != nil {
		return nil, err
	}
	var segments []cache.Segment
	for decoder.More() {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		var key []*string
		if err := decoder.Decode(&key); err != nil {
			return nil, err
		}
		if len(key) != 2 || key[0] == nil || key[1] == nil {
			return nil, errors.New("invalid cache segment key")
		}
		segments = append(segments, cache.Segment{Label: *key[0], SHA: *key[1]})
	}
	if len(segments) == 0 {
		return nil, errors.New("empty cache snapshot keys")
	}
	if err := expectHeadDelims(decoder, "]{"); err != nil {
		return nil, err
	}
	for decoder.More() {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		key, err := decoder.Token()
		if err != nil {
			return nil, err
		}
		text, _ := key.(string)
		index, err := strconv.Atoi(text)
		if err != nil || index < 0 || index >= len(segments) {
			return nil, errors.New("invalid cache segment source index")
		}
		var rawSource json.RawMessage
		if err := decoder.Decode(&rawSource); err != nil {
			return nil, err
		}
		source, err := decodeSource(rawSource)
		if err != nil {
			return nil, err
		}
		segments[index].Src = source
	}
	if err := expectHeadDelims(decoder, "}]"); err != nil {
		return nil, err
	}
	if _, err := decoder.Token(); err != io.EOF {
		if err != nil {
			return nil, err
		}
		return nil, errors.New("unexpected data after cache snapshot")
	}
	actual, err := cache.FingerprintContext(ctx, segments)
	if err != nil {
		return nil, err
	}
	if actual != fingerprint {
		return nil, errors.New("cache snapshot fingerprint mismatch")
	}
	return segments, nil
}

func expectHeadDelims(decoder *json.Decoder, delims string) error {
	for _, delim := range delims {
		token, err := decoder.Token()
		if err != nil {
			return err
		}
		if token != json.Delim(delim) {
			return errors.New("invalid cache snapshot shape")
		}
	}
	return nil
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
