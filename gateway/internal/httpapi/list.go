package httpapi

import (
	"context"
	"crypto/subtle"
	"net/http"
	"regexp"
	"sync"
	"time"
)

const maxListGeneration = 1<<53 - 1
const listBatchRows = 8
const listCoalesce = 25 * time.Millisecond

// SessionListSource returns immutable snapshots. ListRows is sorted. ListChanges
// follows the requested IDs in order, with nil for removals. Release application
// locks before notifying Server of a change and do not notify from these reads.
type SessionListSource interface {
	ListRows(context.Context) ([]SessionListRow, error)
	ListChanges(context.Context, []string) ([]*SessionListRow, error)
}

type SessionListRow struct {
	ID               string             `json:"id"`
	Name             *string            `json:"name"`
	CreatedAt        *string            `json:"created_at"`
	TemplateName     *string            `json:"template_name"`
	Workspace        *string            `json:"workspace"`
	ParentSessionID  *string            `json:"parent_session_id"`
	LastInteraction  *string            `json:"last_interaction"`
	LastTurnEnd      *string            `json:"last_turn_end"`
	LastTurnSubtype  *string            `json:"last_turn_subtype"`
	Status           string             `json:"status"`
	Tags             []string           `json:"tags"`
	TagMeta          map[string]TagMeta `json:"tag_meta"`
	ModelID          *string            `json:"model_id"`
	ModelName        *string            `json:"model_name"`
	ProviderName     *string            `json:"provider_name"`
	ModelDisplayName *string            `json:"model_display_name"`
	SortTime         float64            `json:"sort_time"`
}

type TagMeta struct {
	AddedAt *string `json:"added_at"`
}

type listState struct {
	token      string
	generation int64
	seq        int64
	visible    map[string]struct{}
	revision   uint64
	scan       *listScan
}

type listScan struct {
	generation int64
	cancel     context.CancelFunc
	dirty      map[string]struct{}
	archive    bool
}

func (s *listState) cancelScan() {
	if s.scan != nil {
		s.scan.cancel()
		s.scan = nil
	}
}

type listWatch struct {
	mu          sync.Mutex
	flushes     sync.WaitGroup
	ctx         context.Context
	cancel      context.CancelFunc
	source      SessionListSource
	states      map[*Client]*listState
	active      int
	pending     []string
	seen        map[string]bool
	archive     bool
	timer       *time.Timer
	epoch       uint64
	revision    uint64
	flushCancel context.CancelFunc
}

func newListWatch(source SessionListSource) *listWatch {
	ctx, cancel := context.WithCancel(context.Background())
	return &listWatch{ctx: ctx, cancel: cancel, source: source, states: make(map[*Client]*listState), seen: make(map[string]bool)}
}

func (l *listWatch) attach(c *Client) string {
	l.mu.Lock()
	defer l.mu.Unlock()
	token := randomID()
	l.states[c] = &listState{token: token}
	return token
}

func (l *listWatch) detach(c *Client) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if state := l.states[c]; state != nil {
		state.cancelScan()
		l.unsubscribe(state, state.generation)
		delete(l.states, c)
	}
}

func (l *listWatch) close() {
	l.cancel()
	l.mu.Lock()
	defer l.mu.Unlock()
	for _, state := range l.states {
		state.cancelScan()
	}
	l.clearPending()
}

// WaitListFlushes joins all batches, including those canceled by earlier resets.
// Call after Close, which fences new batches under the list lock.
func (s *Server) WaitListFlushes() {
	if s.list != nil {
		s.list.flushes.Wait()
	}
}

func (l *listWatch) clearPending() {
	if l.timer != nil {
		l.timer.Stop()
		l.timer = nil
	}
	if l.flushCancel != nil {
		l.flushCancel()
		l.flushCancel = nil
	}
	l.epoch++
	l.revision++
	l.pending = nil
	clear(l.seen)
	l.archive = false
}

func (l *listWatch) unsubscribe(state *listState, generation int64) {
	if state.scan != nil && state.scan.generation <= generation {
		state.cancelScan()
	}
	if generation < state.generation {
		return
	}
	state.generation = generation
	if state.visible != nil {
		state.visible = nil
		l.active--
		if l.active == 0 {
			l.clearPending()
		}
	}
}

var listToken = regexp.MustCompile(`^[a-f0-9]{32}$`)

type SessionListSnapshot struct {
	Generation int64            `json:"generation"`
	Seq        int64            `json:"seq"`
	Sessions   []SessionListRow `json:"sessions"`
}

func (s *Server) listSubscription(subscribe bool) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		var body struct {
			Generation int64  `json:"generation"`
			Token      string `json:"token"`
		}
		if err := DecodeJSON(w, r, &body); err != nil {
			WriteError(w, err)
			return
		}
		if body.Generation < 1 || body.Generation > maxListGeneration || !listToken.MatchString(body.Token) {
			WriteError(w, &Error{Status: 422, Detail: "invalid session list generation or token"})
			return
		}
		id, err := RequireClientID(r)
		if err != nil {
			WriteError(w, err)
			return
		}
		c := s.Client(id)
		if c == nil {
			WriteError(w, &Error{Status: 400, Detail: "client not connected"})
			return
		}
		value, err := s.list.subscription(r.Context(), c, body.Generation, body.Token, subscribe)
		if err != nil {
			WriteError(w, err)
			return
		}
		WriteJSON(w, 200, value)
	}
}

func (l *listWatch) subscription(ctx context.Context, c *Client, generation int64, token string, subscribe bool) (any, error) {
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	stop := context.AfterFunc(c.ctx, cancel)
	defer stop()
	l.mu.Lock()
	state, err := l.authorize(c, token)
	if err != nil {
		l.mu.Unlock()
		return nil, err
	}
	if !subscribe {
		l.unsubscribe(state, generation)
		l.mu.Unlock()
		return OK{true}, nil
	}
	if generation <= state.generation || (state.scan != nil && generation <= state.scan.generation) {
		l.mu.Unlock()
		return nil, &Error{Status: 409, Detail: "session list generation is obsolete"}
	}
	state.cancelScan()
	scan := &listScan{generation: generation, cancel: cancel, dirty: make(map[string]struct{})}
	state.scan = scan
	l.mu.Unlock()

	rows, err := l.source.ListRows(ctx)
	result := make([]SessionListRow, len(rows))
	visible := make(map[string]struct{}, len(rows))
	for i, row := range rows {
		visible[row.ID] = struct{}{}
		result[i] = normalizeRow(row)
	}

	l.mu.Lock()
	defer l.mu.Unlock()
	if state.scan != scan {
		return nil, &Error{Status: 409, Detail: "session list snapshot invalidated"}
	}
	state.scan = nil
	if err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if state.visible == nil {
		l.active++
	}
	state.generation, state.seq, state.revision = generation, 0, l.revision
	state.visible = visible
	if len(scan.dirty) != 0 || scan.archive {
		// Republish concurrent changes after the snapshot even if an earlier generation already saw them.
		l.revision++
		for id := range scan.dirty {
			l.markPending(id)
		}
		l.archive = l.archive || scan.archive
		l.schedule(listCoalesce)
	}
	return SessionListSnapshot{Generation: generation, Sessions: result}, nil
}

func (l *listWatch) authorize(c *Client, token string) (*listState, error) {
	state := l.states[c]
	if state == nil || c.ctx.Err() != nil || l.ctx.Err() != nil {
		return nil, &Error{Status: 400, Detail: "client is not connected for session list events"}
	}
	if subtle.ConstantTimeCompare([]byte(token), []byte(state.token)) != 1 {
		return nil, &Error{Status: 403, Detail: "invalid session list subscription token"}
	}
	return state, nil
}

func normalizeRow(row SessionListRow) SessionListRow {
	if row.Tags == nil {
		row.Tags = []string{}
	}
	if row.TagMeta == nil {
		row.TagMeta = map[string]TagMeta{}
	}
	if row.Status == "" {
		row.Status = "inactive"
	}
	return row
}

func (s *Server) SessionChanged(id string) {
	if s.list != nil {
		s.list.changed(id, false)
	}
}

func (s *Server) ArchiveChanged() {
	if s.list != nil {
		s.list.changed("", true)
	}
}

func (s *Server) ResetSessionList() {
	if s.list != nil {
		s.list.mu.Lock()
		defer s.list.mu.Unlock()
		s.list.reset()
	}
}

func (l *listWatch) changed(id string, archive bool) {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.revision++
	if l.ctx.Err() != nil {
		return
	}
	for _, state := range l.states {
		if state.scan != nil {
			if archive {
				state.scan.archive = true
			} else {
				state.scan.dirty[id] = struct{}{}
			}
		}
	}
	if l.active == 0 {
		return
	}
	if archive {
		l.archive = true
	} else {
		l.markPending(id)
	}
	l.schedule(listCoalesce)
}

func (l *listWatch) markPending(id string) {
	if !l.seen[id] {
		l.pending = append(l.pending, id)
		l.seen[id] = true
	}
}

func (l *listWatch) schedule(delay time.Duration) {
	if l.timer == nil && l.flushCancel == nil {
		epoch := l.epoch
		l.timer = time.AfterFunc(delay, func() { l.flush(epoch) })
	}
}

type SessionListChanged struct {
	Type           string           `json:"type"`
	Generation     int64            `json:"generation"`
	Seq            int64            `json:"seq"`
	Upsert         []SessionListRow `json:"upsert"`
	Remove         []string         `json:"remove"`
	ArchiveChanged bool             `json:"archive_changed,omitempty"`
}

type SessionListReset struct {
	Type       string `json:"type"`
	Generation int64  `json:"generation"`
	Seq        int64  `json:"seq"`
}

func (l *listWatch) flush(epoch uint64) {
	l.mu.Lock()
	if epoch != l.epoch || l.ctx.Err() != nil {
		l.mu.Unlock()
		return
	}
	l.flushes.Add(1)
	defer l.flushes.Done()
	l.timer = nil
	ctx, cancel := context.WithCancel(l.ctx)
	l.flushCancel = cancel
	defer cancel()
	n := min(len(l.pending), listBatchRows)
	ids := append([]string(nil), l.pending[:n]...)
	for _, id := range ids {
		delete(l.seen, id)
	}
	clear(l.pending[:n])
	l.pending = l.pending[n:]
	archive, revision := l.archive, l.revision
	l.archive = false
	l.mu.Unlock()

	upsert, remove, ok := l.projectRows(ctx, ids)

	l.mu.Lock()
	defer l.mu.Unlock()
	if epoch != l.epoch || l.ctx.Err() != nil {
		return
	}
	l.flushCancel = nil
	if !ok {
		l.reset()
		return
	}
	for c, state := range l.states {
		// A snapshot published after this batch began already covers its changes.
		if state.visible == nil || state.revision >= revision {
			continue
		}
		removed := make([]string, 0, len(remove))
		for _, id := range remove {
			if _, visible := state.visible[id]; visible {
				removed = append(removed, id)
			}
		}
		if len(upsert) == 0 && len(removed) == 0 && !archive {
			continue
		}
		if !sendListChanges(c, state, upsert, removed, archive) {
			l.resetClient(c, state)
			continue
		}
		for _, id := range removed {
			delete(state.visible, id)
		}
		for _, row := range upsert {
			state.visible[row.ID] = struct{}{}
		}
	}
	if l.active > 0 && (len(l.pending) > 0 || l.archive) {
		l.schedule(0)
	}
}

func (l *listWatch) projectRows(ctx context.Context, ids []string) ([]SessionListRow, []string, bool) {
	upsert := make([]SessionListRow, 0, len(ids))
	remove := make([]string, 0, len(ids))
	if len(ids) == 0 {
		return upsert, remove, true
	}
	rows, err := l.source.ListChanges(ctx, ids)
	if err != nil || ctx.Err() != nil || len(rows) != len(ids) {
		return nil, nil, false
	}
	for i, row := range rows {
		id := ids[i]
		if row == nil {
			remove = append(remove, id)
		} else if row.ID != id {
			return nil, nil, false
		} else {
			upsert = append(upsert, normalizeRow(*row))
		}
	}
	return upsert, remove, true
}

func sendListChanges(c *Client, state *listState, upsert []SessionListRow, remove []string, archive bool) bool {
	frame := SessionListChanged{"session_list_changed", state.generation, state.seq + 1, upsert, remove, archive}
	data, err := encodeJSON(frame)
	if err != nil {
		return false
	}
	if len(data) > SoftFrameBytes {
		if len(upsert) < 2 {
			return false
		}
		middle := len(upsert) / 2
		return sendListChanges(c, state, upsert[:middle], []string{}, false) &&
			sendListChanges(c, state, upsert[middle:], remove, archive)
	}
	if !c.enqueue(outbound{frames: [][]byte{data}, bytes: len(data)}) {
		return false
	}
	state.seq++
	return true
}

func (l *listWatch) resetClient(c *Client, state *listState) {
	frame := SessionListReset{"session_list_reset", state.generation, state.seq + 1}
	c.Enqueue(Event{frame.Type, frame})
	l.unsubscribe(state, state.generation)
}

func (l *listWatch) reset() {
	for c, state := range l.states {
		state.cancelScan()
		if state.visible != nil {
			l.resetClient(c, state)
		}
	}
	l.clearPending()
}
