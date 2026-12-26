package process

import (
	"bytes"
	"errors"
	"io"
	"os"
)

const captureMemoryLimit = 256 * 1024

// captureBuffer spills above a fixed memory budget. The final materialization
// allocates exactly the size of a spilled stream for full-result consumers.
type captureBuffer struct {
	scratchDir string
	memory     bytes.Buffer
	file       *os.File
	size       int
}

func (b *captureBuffer) Write(data []byte) (int, error) {
	if b.file == nil && len(data) <= captureMemoryLimit-b.memory.Len() {
		return b.memory.Write(data)
	}
	if b.file == nil {
		if b.scratchDir != "" {
			if err := os.MkdirAll(b.scratchDir, 0o700); err != nil {
				return 0, err
			}
		}
		file, err := os.CreateTemp(b.scratchDir, "wing-process-*")
		if err != nil {
			return 0, err
		}
		b.file = file
		b.size, err = file.Write(b.memory.Bytes())
		if err != nil {
			return 0, err
		}
		b.memory = bytes.Buffer{}
	}
	n, err := b.file.Write(data)
	b.size += n
	return n, err
}

func (b *captureBuffer) bytes() ([]byte, error) {
	if b.file == nil {
		return b.memory.Bytes(), nil
	}
	data := make([]byte, b.size)
	n, err := b.file.ReadAt(data, 0)
	return data[:n], err
}

func (b *captureBuffer) close() {
	if b.file != nil {
		_ = b.file.Close()
		_ = os.Remove(b.file.Name())
	}
}

func capture(src *os.File, dst io.Writer, done chan<- error) {
	_, err := io.Copy(dst, src)
	_ = src.Close()
	// The runner deliberately closes a pipe if an escaped descendant holds it.
	if err != nil && !errors.Is(err, os.ErrClosed) {
		done <- err
	} else {
		done <- nil
	}
}
