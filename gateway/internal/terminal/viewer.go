package terminal

import (
	"io"
	"os"
	"time"
)

type Attachment struct {
	ID       string `json:"id"`
	Cols     int    `json:"cols"`
	Rows     int    `json:"rows"`
	PID      int    `json:"pid"`
	Replayed bool   `json:"replayed"`
}

type Viewer struct {
	term   *Terminal
	output outputBuffer
	ready  chan struct{}
	done   chan struct{}
	code   int
	reason string
	exit   *ExitStatus
}

func (t *Terminal) Attach(cols, rows int) (*Viewer, Attachment, []byte, error) {
	if !ValidSize(cols, rows) {
		return nil, Attachment{}, nil, &os.PathError{Op: "resize", Path: t.info.ID, Err: os.ErrInvalid}
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	if t.closed {
		return nil, Attachment{}, nil, ErrMissing
	}
	if t.viewer != nil {
		t.viewer.finish(4009, "superseded")
	}
	viewer := &Viewer{term: t, ready: make(chan struct{}, 1), done: make(chan struct{})}
	t.viewer = viewer
	t.detachedAt = time.Time{}
	t.resize(cols, rows, false)
	select {
	case <-t.pumped:
		viewer.endOutput(t.info.Exit)
	default:
	}
	info := Attachment{t.info.ID, t.info.Cols, t.info.Rows, t.info.PID, t.history.truncated}
	return viewer, info, t.history.replay(), nil
}

func (t *Terminal) resize(cols, rows int, redraw bool) {
	if t.info.Alive {
		_ = resize(t.master, cols, rows, redraw)
	}
	t.info.Cols, t.info.Rows = cols, rows
}

func (v *Viewer) Resize(cols, rows int) {
	t := v.term
	t.mu.Lock()
	defer t.mu.Unlock()
	if t.viewer == v && !t.closed && ValidSize(cols, rows) {
		t.resize(cols, rows, false)
	}
}

func (v *Viewer) Redraw() {
	t := v.term
	t.mu.Lock()
	defer t.mu.Unlock()
	if t.viewer == v && !t.closed {
		t.resize(t.info.Cols, t.info.Rows, true)
	}
}

func (v *Viewer) Input(reader io.Reader) {
	buf := make([]byte, inputChunkBytes)
	for {
		n, err := reader.Read(buf)
		if n != 0 && !v.write(buf[:n]) {
			return
		}
		if err != nil {
			return
		}
	}
}

func (v *Viewer) ownsInput() bool {
	t := v.term
	t.mu.Lock()
	defer t.mu.Unlock()
	return t.viewer == v && !t.closed && t.info.Alive
}

func (v *Viewer) write(data []byte) bool {
	t := v.term
	t.inputMu.Lock()
	defer t.inputMu.Unlock()
	if !v.ownsInput() {
		return false
	}
	// Once accepted by the PTY owner, this chunk drains before replacement input.
	_, err := t.master.Write(data)
	return err == nil
}

func (v *Viewer) Detach() {
	t := v.term
	t.mu.Lock()
	defer t.mu.Unlock()
	if t.viewer == v {
		t.detachViewer(1000, "")
	}
}

func (t *Terminal) detachViewer(code int, reason string) {
	t.viewer.finish(code, reason)
	t.viewer = nil
	t.detachedAt = time.Now()
}

func (v *Viewer) finish(code int, reason string) {
	v.code, v.reason = code, reason
	v.output = outputBuffer{}
	close(v.done)
}

func (v *Viewer) queueOutput(data []byte) bool {
	if !v.output.push(data) {
		return false
	}
	v.notifyOutput()
	return true
}

func (v *Viewer) endOutput(status *ExitStatus) {
	v.exit = status
	v.notifyOutput()
}

func (v *Viewer) notifyOutput() {
	select {
	case v.ready <- struct{}{}:
	default:
	}
}

// OutputReady signals pending bytes or an exit. The viewer has a single reader.
func (v *Viewer) OutputReady() <-chan struct{} { return v.ready }

// ReadOutput copies pending bytes into the writer's frame buffer. An exit is
// available after all pending bytes have been handed to the writer.
func (v *Viewer) ReadOutput(dst []byte) (int, *ExitStatus) {
	v.term.mu.Lock()
	defer v.term.mu.Unlock()
	if v.term.viewer != v {
		return 0, nil
	}
	if n := v.output.read(dst); n > 0 {
		if v.output.size > 0 || v.exit != nil {
			v.notifyOutput()
		}
		return n, nil
	}
	return 0, v.exit
}

func (v *Viewer) Done() <-chan struct{} { return v.done }

func (v *Viewer) CloseStatus() (int, string) {
	<-v.done
	return v.code, v.reason
}
