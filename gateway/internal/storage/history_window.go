package storage

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
)

// HistorySnapshot is one confirmed plain-JSONL prefix. Reads never cross size,
// even while another writer appends to the same session.
type HistorySnapshot struct {
	file      io.ReaderAt
	size      int64
	head      *io.SectionReader
	readBytes int64
}

func newHistorySnapshot(file io.ReaderAt, size int64) *HistorySnapshot {
	return &HistorySnapshot{file: file, size: size, head: io.NewSectionReader(file, 0, size)}
}

// NewHistorySnapshot wraps one fixed plain-JSONL prefix for callers and tests.
func NewHistorySnapshot(file io.ReaderAt, size int64) *HistorySnapshot {
	return newHistorySnapshot(file, size)
}

func (s *HistorySnapshot) Size() int64      { return s.size }
func (s *HistorySnapshot) ReadBytes() int64 { return s.readBytes }

func (s *HistorySnapshot) Read(p []byte) (int, error) {
	n, err := s.head.Read(p)
	s.readBytes += int64(n)
	return n, err
}

func (s *HistorySnapshot) ReadAt(p []byte, off int64) (int, error) {
	if off < 0 {
		return 0, errors.New("history snapshot offset is negative")
	}
	if off >= s.size {
		return 0, io.EOF
	}
	want := len(p)
	if remaining := s.size - off; int64(want) > remaining {
		want = int(remaining)
	}
	n, err := s.file.ReadAt(p[:want], off)
	s.readBytes += int64(n)
	if n < want {
		if err == nil || errors.Is(err, io.EOF) {
			err = io.ErrUnexpectedEOF
		}
		return n, err
	}
	if len(p) > want {
		return n, io.EOF
	}
	if errors.Is(err, io.EOF) {
		err = nil
	}
	return n, err
}

// ScanFrom streams the confirmed prefix from a line boundary using the same
// read view as a forward scan.
func (s *HistorySnapshot) ScanFrom(start int64, yield func(json.RawMessage) bool) error {
	if start < 0 || start > s.size {
		return io.ErrUnexpectedEOF
	}
	length := s.size - start
	reader := &countingReader{reader: io.NewSectionReader(s.file, start, length), count: &s.readBytes}
	return scanHistory(reader, length, yield)
}

type countingReader struct {
	reader io.Reader
	count  *int64
}

func (r *countingReader) Read(p []byte) (int, error) {
	n, err := r.reader.Read(p)
	*r.count += int64(n)
	return n, err
}

// Reverse yields complete physical lines from the end of the confirmed prefix.
// The line slice is only valid during the callback. A chunk is pure I/O: lines
// may span any number of chunks.
func (s *HistorySnapshot) Reverse(yield func(line []byte, start int64) bool) error {
	const chunkSize = 64 << 10
	chunk := make([]byte, chunkSize)
	var fragments [][]byte
	var line []byte
	end := s.size
	for end > 0 {
		start := end - int64(len(chunk))
		if start < 0 {
			start = 0
		}
		n := int(end - start)
		read, err := s.ReadAt(chunk[:n], start)
		if err != nil {
			return err
		}
		data := chunk[:read]
		pos := len(data)
		if end == s.size && pos > 0 && data[pos-1] == '\n' {
			pos--
		}
		for pos > 0 {
			index := bytes.LastIndexByte(data[:pos], '\n')
			if index < 0 {
				break
			}
			line = line[:0]
			line = append(line, data[index+1:pos]...)
			for i := len(fragments) - 1; i >= 0; i-- {
				line = append(line, fragments[i]...)
			}
			clear(fragments)
			fragments = fragments[:0]
			if !yield(line, start+int64(index+1)) {
				return nil
			}
			pos = index
		}
		if pos > 0 {
			fragments = append(fragments, bytes.Clone(data[:pos]))
		}
		end = start
	}
	if s.size > 0 {
		line = line[:0]
		for i := len(fragments) - 1; i >= 0; i-- {
			line = append(line, fragments[i]...)
		}
		if !yield(line, 0) {
			return nil
		}
	}
	return nil
}
