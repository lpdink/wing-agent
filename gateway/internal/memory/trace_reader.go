package memory

import (
	"bufio"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"hash"
	"io"
	"os"
)

const (
	traceReadBytes = 512 * 1024
	traceReadLines = 32
	traceLineLimit = 32 * 1024 * 1024
	prefixBlock    = 64 * 1024
)

var errHistoryChanged = errors.New("history prefix changed or shrank")

// OpenHistory opens a stable snapshot of confirmed history. A negative size
// identifies a gzip stream. The caller closes the file. A nil file means absent.
type OpenHistory func(context.Context, string) (file *os.File, size int64, frozen bool, err error)

type historyPrefix struct {
	blocks []byte
	tail   hash.Hash
	offset int64
}

func newPrefix() historyPrefix { return historyPrefix{tail: sha256.New()} }

func (p *historyPrefix) add(data []byte) {
	for len(data) > 0 {
		n := min(len(data), prefixBlock-int(p.offset%prefixBlock))
		_, _ = p.tail.Write(data[:n])
		p.offset += int64(n)
		data = data[n:]
		if p.offset%prefixBlock == 0 {
			sum := sha256.Sum256(p.tail.Sum(bytes.Clone(p.blocks)))
			p.blocks = sum[:]
			p.tail.Reset()
		}
	}
}

func (p *historyPrefix) digest() []byte {
	blocks := make([]byte, sha256.Size, sha256.Size*2)
	copy(blocks, p.blocks)
	return p.tail.Sum(blocks)
}

func (p *historyPrefix) checkpoint() checkpoint { return checkpoint{p.offset, p.digest()} }

type traceReader struct {
	file                              *os.File
	gzip                              *gzip.Reader
	source                            io.Reader
	buffer                            *bufio.Reader
	upper                             int64
	frozen, compressed                bool
	key, fileVersion                  string
	prefix                            historyPrefix
	line                              []byte
	verified, replaying, ready, atEOF bool
}

func openTraceReader(ctx context.Context, open OpenHistory, id string) (*traceReader, error) {
	file, size, frozen, err := open(ctx, id)
	if err != nil || file == nil {
		return nil, err
	}
	info, err := file.Stat()
	if err != nil {
		_ = file.Close()
		return nil, err
	}
	return &traceReader{file: file, upper: size, frozen: frozen || size < 0, compressed: size < 0, fileVersion: historyFileKey(info),
		key: fmt.Sprintf("%d:%d:%s", flag(size < 0), flag(frozen || size < 0), historyFileKey(info)), prefix: newPrefix()}, nil
}

func flag(value bool) int {
	if value {
		return 1
	}
	return 0
}

func (r *traceReader) reset() error {
	if _, err := r.file.Seek(0, io.SeekStart); err != nil {
		return err
	}
	r.prefix = newPrefix()
	if r.compressed {
		var err error
		if r.gzip == nil {
			r.gzip, err = gzip.NewReader(r.file)
		} else {
			err = r.gzip.Reset(r.file)
		}
		if err != nil {
			return err
		}
		r.source = r.gzip
	} else {
		r.source = io.LimitReader(r.file, r.upper)
	}
	return nil
}

func (r *traceReader) close() error {
	if r.gzip != nil {
		return errors.Join(r.gzip.Close(), r.file.Close())
	}
	return r.file.Close()
}

func (r *traceReader) checkVersion() error {
	info, err := r.file.Stat()
	if err != nil {
		return err
	}
	if historyFileKey(info) != r.fileVersion && (r.compressed || info.Size() <= r.upper) {
		return errors.New("history changed during the snapshot read")
	}
	return nil
}

// verify checks both cursor prefixes before exposing records. Gzip has to be
// checked to EOF first, since corruption can otherwise follow valid records.
func (r *traceReader) verify(c traceCursor) (bool, error) {
	if r.ready {
		return true, nil
	}
	if r.replaying {
		return r.seekCommitted(c, traceReadBytes)
	}
	if r.source == nil {
		if err := r.reset(); err != nil {
			return false, err
		}
	}
	budget := traceReadBytes
	for budget > 0 && !r.verified {
		var target int64 = -1
		var expected []byte
		switch {
		case r.prefix.offset < c.offset:
			target, expected = c.offset, c.prefix
		case r.prefix.offset < c.pendingOffset:
			target, expected = c.pendingOffset, c.pendingPrefix
		case !r.compressed:
			r.verified = true
			continue
		}
		size := budget
		if target >= 0 {
			size = int(min(int64(size), target-r.prefix.offset))
		}
		data := make([]byte, min(size, prefixBlock))
		n, err := r.source.Read(data)
		if n > 0 {
			budget -= n
			r.prefix.add(data[:n])
			if r.prefix.offset == target && !bytes.Equal(r.prefix.digest(), expected) {
				return false, errHistoryChanged
			}
		}
		if errors.Is(err, io.EOF) {
			if r.prefix.offset < max(c.offset, c.pendingOffset) {
				return false, errHistoryChanged
			}
			if r.compressed {
				r.upper = r.prefix.offset
			}
			r.verified = true
		} else if err != nil {
			return false, err
		}
	}
	if !r.verified {
		return false, nil
	}
	if err := r.checkVersion(); err != nil {
		return false, err
	}
	if r.prefix.offset != c.offset {
		r.replaying = true
		if r.prefix.offset != 0 {
			if err := r.reset(); err != nil {
				return false, err
			}
			// The original verified size still bounds the gzip replay.
		}
		return r.seekCommitted(c, budget)
	}
	r.buffer = bufio.NewReaderSize(r.source, prefixBlock)
	r.ready = true
	return true, nil
}

func (r *traceReader) seekCommitted(c traceCursor, budget int) (bool, error) {
	for budget > 0 && r.prefix.offset < c.offset {
		data := make([]byte, min(int64(budget), int64(prefixBlock), c.offset-r.prefix.offset))
		if _, err := io.ReadFull(r.source, data); err != nil {
			return false, err
		}
		r.prefix.add(data)
		budget -= len(data)
	}
	if r.prefix.offset != c.offset {
		return false, nil
	}
	if c.offset > 0 && !bytes.Equal(r.prefix.digest(), c.prefix) {
		return false, errHistoryChanged
	}
	r.buffer = bufio.NewReaderSize(r.source, prefixBlock)
	r.ready = true
	return true, nil
}

type traceBatch struct {
	end                   checkpoint
	segments              []document
	counts                traceCounts
	eof, partial, damaged bool
	saved                 int
}

func (r *traceReader) read(p *projection, root, id string) (traceBatch, error) {
	var batch traceBatch
	collect := func(items []evidence) {
		for _, e := range items {
			if e.model != nil {
				batch.counts.modelKnown++
			}
			if e.title != "User" {
				batch.counts.modelTotal++
			}
			if e.workspace != nil {
				batch.counts.workspaceKnown++
			}
			batch.counts.workspaceTotal++
			batch.segments = append(batch.segments, e.segments(root, id)...)
		}
	}
	for read, lines := 0, 0; read < traceReadBytes && lines < traceReadLines && !r.atEOF; {
		line, err := r.buffer.ReadSlice('\n')
		read += len(line)
		if len(r.line)+len(line) > traceLineLimit {
			return traceBatch{}, errOversized
		}
		r.line = append(r.line, line...)
		r.prefix.add(line)
		if err == bufio.ErrBufferFull {
			continue
		}
		if err != nil && !errors.Is(err, io.EOF) {
			return traceBatch{}, err
		}
		if errors.Is(err, io.EOF) {
			if r.prefix.offset != r.upper {
				return traceBatch{}, io.ErrUnexpectedEOF
			}
			r.atEOF = true
			if len(r.line) == 0 || !r.frozen {
				break
			}
			if trimmed := bytes.TrimSpace(r.line); len(trimmed) > 0 && !validTraceObject(trimmed) {
				batch.damaged = true
				break
			}
		}
		items, err := p.consume(r.line, r.prefix.checkpoint(), &batch.counts)
		if err != nil {
			return traceBatch{}, err
		}
		collect(items)
		r.line = r.line[:0]
		lines++
	}
	batch.eof = r.atEOF
	batch.partial = r.atEOF && !r.frozen && (len(r.line) > 0 || p.turn.pending())
	if batch.eof && !batch.partial && (!batch.damaged || !p.turn.damaged()) {
		collect(p.finish(&batch.counts, false))
	}
	batch.end = p.ready
	return batch, r.checkVersion()
}
