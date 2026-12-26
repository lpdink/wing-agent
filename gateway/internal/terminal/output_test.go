package terminal

import (
	"bytes"
	"fmt"
	"testing"
)

func TestViewerOutputCoalescesSmallReadsBeforeExit(t *testing.T) {
	term := &Terminal{pumped: make(chan struct{})}
	viewer, _, _, err := term.Attach(80, 24)
	if err != nil {
		t.Fatal(err)
	}
	var want bytes.Buffer
	for line := range 5100 {
		data := fmt.Appendf(nil, "output-line-%04d\r\n", line)
		want.Write(data)
		term.appendOutput(data)
	}
	select {
	case <-viewer.Done():
		code, reason := viewer.CloseStatus()
		t.Fatalf("small chunks overflowed viewer: %d %s", code, reason)
	default:
	}
	code := 7
	term.mu.Lock()
	viewer.endOutput(&ExitStatus{Code: &code})
	term.mu.Unlock()

	frame := make([]byte, OutputFrameBytes)
	var got bytes.Buffer
	for remaining := want.Len(); remaining > 0; {
		awaitTerminalOutput(t, viewer)
		n, status := viewer.ReadOutput(frame)
		if status != nil || n != min(remaining, OutputFrameBytes) {
			t.Fatalf("output before exit: %d bytes, exit=%v, remaining=%d", n, status, remaining)
		}
		got.Write(frame[:n])
		remaining -= n
	}
	if !bytes.Equal(got.Bytes(), want.Bytes()) {
		t.Fatal("viewer output changed the PTY byte stream")
	}
	awaitTerminalOutput(t, viewer)
	n, status := viewer.ReadOutput(frame)
	if n != 0 || status == nil || status.Code == nil || *status.Code != code {
		t.Fatalf("exit after drain: %d bytes, exit=%+v", n, status)
	}
}

func awaitTerminalOutput(t *testing.T, viewer *Viewer) {
	t.Helper()
	select {
	case <-viewer.OutputReady():
	default:
		t.Fatal("pending terminal output was not signaled")
	}
}

func TestOutputBufferGrowsAcrossWrap(t *testing.T) {
	var queue outputBuffer
	initial := bytes.Repeat([]byte("A"), 3000)
	queue.push(initial)
	rendered := make([]byte, 2500)
	if n := queue.read(rendered); n != len(rendered) || !bytes.Equal(rendered, initial[:2500]) {
		t.Fatal("initial output did not drain correctly")
	}
	wrapped := bytes.Repeat([]byte("BC"), 1550)
	queue.push(wrapped)
	if len(queue.data) != 4096 || queue.head+queue.size <= len(queue.data) {
		t.Fatal("test did not wrap before growing")
	}
	grown := bytes.Repeat([]byte("DE"), 550)
	queue.push(grown)
	want := append(append(bytes.Clone(initial[2500:]), wrapped...), grown...)
	rendered = make([]byte, len(want))
	if n := queue.read(rendered); n != len(want) || !bytes.Equal(rendered, want) || queue.size != 0 {
		t.Fatal("wrapped backlog changed during growth")
	}
}
