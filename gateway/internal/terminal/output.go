package terminal

// OutputFrameBytes is the maximum size of one live terminal output frame.
const OutputFrameBytes = 64 << 10

const viewerOutputBytes = 8 << 20

// outputBuffer holds pending viewer bytes independently of the PTY read sizes.
// Terminal.mu serializes pushes and reads. The backing allocation grows on
// demand and never exceeds the viewer byte budget.
type outputBuffer struct {
	data []byte
	head int
	size int
}

func (b *outputBuffer) push(data []byte) bool {
	if len(data) > viewerOutputBytes-b.size {
		return false
	}
	if len(data) == 0 {
		return true
	}
	if needed := b.size + len(data); needed > len(b.data) {
		grown := make([]byte, min(viewerOutputBytes, max(4096, 2*len(b.data), needed)))
		size := b.read(grown)
		b.data, b.head, b.size = grown, 0, size
	}
	tail := (b.head + b.size) % len(b.data)
	first := copy(b.data[tail:], data)
	copy(b.data, data[first:])
	b.size += len(data)
	return true
}

func (b *outputBuffer) read(dst []byte) int {
	n := min(len(dst), b.size)
	if n == 0 {
		return 0
	}
	first := copy(dst[:n], b.data[b.head:])
	copy(dst[first:n], b.data[:n-first])
	b.head = (b.head + n) % len(b.data)
	b.size -= n
	return n
}
