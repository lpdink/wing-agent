package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os/exec"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/terminal"
)

var terminalID = regexp.MustCompile(`^t-[0-9a-f]{8}$`)
var dimension = regexp.MustCompile(`^[0-9]{1,3}$`)

type SessionWorkspace func(context.Context, string) (string, error)

type terminalSize struct {
	Cols json.RawMessage `json:"cols"`
	Rows json.RawMessage `json:"rows"`
}

func (size terminalSize) dimensions() (int, int, bool) {
	var cols, rows int
	if json.Unmarshal(size.Cols, &cols) != nil || json.Unmarshal(size.Rows, &rows) != nil {
		return 0, 0, false
	}
	return cols, rows, terminal.ValidSize(cols, rows)
}

func (s *Server) registerTerminal() {
	s.router.HandleFunc(http.MethodGet, "/api/terminal/list", func(w http.ResponseWriter, _ *http.Request) {
		WriteJSON(w, 200, struct {
			Terminals []terminal.Info `json:"terminals"`
		}{s.options.Terminals.List()})
	})
	s.router.HandleFunc(http.MethodPost, "/api/terminal/create", s.createTerminal)
	s.router.HandleFunc(http.MethodPost, "/api/terminal/close", s.closeTerminal)
}

func (s *Server) createTerminal(w http.ResponseWriter, r *http.Request) {
	var request struct {
		terminalSize
		CWD       *string `json:"cwd"`
		SessionID *string `json:"session_id"`
		Shell     *string `json:"shell"`
	}
	if err := DecodeJSON(w, r, &request); err != nil {
		if !errors.Is(err, errMissingBody) {
			WriteError(w, err)
			return
		}
	}
	cols, rows, valid := request.dimensions()
	if !valid {
		WriteError(w, &Error{Status: 400, Detail: "cols and rows must be integers in 1..500"})
		return
	}
	cwd, err := s.terminalWorkspace(r.Context(), request.SessionID, request.CWD)
	if err != nil {
		WriteError(w, err)
		return
	}
	info, err := s.options.Terminals.Create(terminal.CreateOptions{CWD: cwd, Shell: request.Shell, SessionID: request.SessionID, Cols: cols, Rows: rows})
	if err != nil {
		WriteError(w, terminalCreateError(err))
		return
	}
	WriteJSON(w, 200, struct {
		Terminal terminal.Info `json:"terminal"`
	}{info})
}

func terminalCreateError(err error) *Error {
	if errors.Is(err, terminal.ErrLimit) {
		return &Error{Status: 409, Detail: err.Error()}
	}
	if errors.Is(err, exec.ErrNotFound) {
		return &Error{Status: 400, Detail: "[Errno 2] " + err.Error()}
	}
	var errno syscall.Errno
	if errors.As(err, &errno) {
		return &Error{Status: 400, Detail: fmt.Sprintf("[Errno %d] %s", errno, err)}
	}
	return &Error{Status: 400, Detail: err.Error()}
}

func (s *Server) terminalWorkspace(ctx context.Context, sessionID, requestedCWD *string) (*string, error) {
	if sessionID == nil {
		return requestedCWD, nil
	}
	if err := ValidateSessionID(*sessionID, "session_id"); err != nil {
		return nil, err
	}
	if s.options.SessionWorkspace == nil {
		return nil, &Error{Status: 404, Detail: "session not found"}
	}
	cwd, err := s.options.SessionWorkspace(ctx, *sessionID)
	if err != nil {
		return nil, err
	}
	if requestedCWD != nil {
		return requestedCWD, nil
	}
	return &cwd, nil
}

func (s *Server) closeTerminal(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID *string `json:"id"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		WriteError(w, err)
		return
	}
	if body.ID == nil {
		WriteError(w, required("id"))
		return
	}
	if !terminalID.MatchString(*body.ID) {
		WriteError(w, &Error{Status: 400, Detail: "invalid terminal id"})
		return
	}
	WriteJSON(w, 200, struct {
		OK
		Closed bool `json:"closed"`
	}{OK{true}, s.options.Terminals.Close(*body.ID)})
}

func allowedTerminalOrigin(r *http.Request) bool {
	if len(r.Header.Values("Origin")) == 0 {
		return true
	}
	origin, err := url.Parse(r.Header.Get("Origin"))
	if err != nil || origin.Hostname() == "" || origin.User != nil || origin.Path != "" || origin.RawQuery != "" || origin.Fragment != "" ||
		(origin.Scheme != "http" && origin.Scheme != "https") {
		return false
	}
	if loopback(strings.ToLower(origin.Hostname())) {
		return true
	}
	host, err := url.Parse(origin.Scheme + "://" + r.Host)
	return err == nil && strings.EqualFold(origin.Hostname(), host.Hostname()) && origin.Port() == host.Port()
}

func (s *Server) serveTerminalWS(w http.ResponseWriter, r *http.Request) {
	policy := s.policy()
	role, ok := policy.authorize(extractKey(r, true))
	if policy.Setup || !ok || role == RoleToolRuntime || !allowedTerminalOrigin(r) {
		w.WriteHeader(http.StatusForbidden)
		return
	}
	conn, err := upgrader.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	defer conn.Close()
	conn.SetReadLimit(HardFrameBytes)
	t := s.options.Terminals.Get(queryLast(r, "id"))
	if t == nil {
		terminalCloseFrame(conn, 4004, "terminal not found")
		return
	}
	cols, rows := queryLast(r, "cols"), queryLast(r, "rows")
	c, _ := strconv.Atoi(cols)
	d, _ := strconv.Atoi(rows)
	if !dimension.MatchString(cols) || !dimension.MatchString(rows) || !terminal.ValidSize(c, d) {
		terminalCloseFrame(conn, 4008, "invalid terminal size")
		return
	}
	viewer, attached, history, err := t.Attach(c, d)
	if err != nil {
		terminalCloseFrame(conn, 4004, "terminal not found")
		return
	}
	defer viewer.Detach()
	defer interruptSocketWrite(conn, viewer.Done())()
	if !terminalWrite(conn, websocket.TextMessage, mustEncode(struct {
		Type string `json:"type"`
		terminal.Attachment
	}{"attached", attached})) || !terminalWrite(conn, websocket.BinaryMessage, history) {
		terminalViewerClose(conn, viewer)
		return
	}
	viewer.Redraw()
	received := make(chan bool, 1)
	go func() { received <- terminalRead(conn, viewer) }()
	output := make([]byte, terminal.OutputFrameBytes)
	for {
		if terminalViewerClose(conn, viewer) {
			return
		}
		select {
		case <-viewer.Done():
			// The next iteration sends the close frame ahead of queued output.
		case invalid := <-received:
			if terminalViewerClose(conn, viewer) {
				return
			}
			if invalid {
				terminalCloseFrame(conn, 4008, "invalid terminal size")
			}
			return
		case <-viewer.OutputReady():
			n, status := viewer.ReadOutput(output)
			if terminalViewerClose(conn, viewer) {
				return
			}
			if status != nil {
				terminalWrite(conn, websocket.TextMessage, mustEncode(struct {
					Type string `json:"type"`
					terminal.ExitStatus
				}{"exit", *status}))
				terminalCloseFrame(conn, websocket.CloseNormalClosure, "")
				return
			}
			if n > 0 && !terminalWrite(conn, websocket.BinaryMessage, output[:n]) {
				terminalViewerClose(conn, viewer)
				return
			}
		}
	}
}

func terminalViewerClose(conn *websocket.Conn, viewer *terminal.Viewer) bool {
	select {
	case <-viewer.Done():
		code, reason := viewer.CloseStatus()
		terminalCloseFrame(conn, code, reason)
		return true
	default:
		return false
	}
}

func terminalRead(conn *websocket.Conn, viewer *terminal.Viewer) (invalidSize bool) {
	for {
		kind, reader, err := conn.NextReader()
		if err != nil {
			return false
		}
		if kind == websocket.BinaryMessage {
			viewer.Input(reader)
			continue
		}
		data, err := io.ReadAll(io.LimitReader(reader, 64<<10))
		if err != nil {
			return false
		}
		var request struct {
			Type string `json:"type"`
			terminalSize
		}
		if json.Unmarshal(data, &request) != nil || request.Type != "resize" {
			continue
		}
		cols, rows, ok := request.dimensions()
		if !ok {
			return true
		}
		viewer.Resize(cols, rows)
	}
}

func terminalWrite(conn *websocket.Conn, kind int, data []byte) bool {
	_ = conn.SetWriteDeadline(time.Now().Add(writeTimeout))
	return conn.WriteMessage(kind, data) == nil
}

func terminalCloseFrame(conn *websocket.Conn, code int, reason string) {
	_ = conn.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(code, reason), time.Now().Add(time.Second))
}
