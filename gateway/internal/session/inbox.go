package session

import (
	"errors"
	"slices"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

var (
	ErrDuplicateRequest = errors.New("request_id already used in this session")
	ErrEmptyInput       = errors.New("message content or media is required")
	ErrInactiveAsk      = errors.New("no active feedback waiter for this tool_call_id")
)

// Input is accepted by a session, independently of the client's connection.
// A nonempty ToolCallID addresses a pending question instead of the turn queue.
type Input struct {
	scope           *promptTools
	RequestID       string
	Content         string
	Media           []conversation.MediaRef
	OriginSessionID string
	Sender          conversation.MessageSender
	ToolCallID      string
	Directed        bool
	OriginProvided  bool
}

const recentRequestLimit = 1024

type inbox struct {
	queued    []Input
	preparing []Input
	reserved  map[string]struct{}
	recent    map[string]struct{}
	order     [recentRequestLimit]string
	next      int
}

func newInbox() inbox {
	return inbox{reserved: make(map[string]struct{}), recent: make(map[string]struct{})}
}

func (q *inbox) checkID(id string) error {
	if _, reserved := q.reserved[id]; reserved {
		return ErrDuplicateRequest
	}
	if _, committed := q.recent[id]; committed {
		return ErrDuplicateRequest
	}
	return nil
}

func (q *inbox) enqueue(in Input) error {
	if err := q.checkID(in.RequestID); err != nil {
		return err
	}
	if in.Content == "" && len(in.Media) == 0 {
		return ErrEmptyInput
	}
	if in.RequestID != "" {
		q.reserved[in.RequestID] = struct{}{}
	}
	in.Media = slices.Clone(in.Media)
	q.queued = append(q.queued, in)
	return nil
}

func (q *inbox) beginBatch() []Input {
	// A scoped prompt is a FIFO boundary in both directions, even on the same socket.
	end := len(q.queued)
	for i, in := range q.queued {
		if in.scope != nil {
			// Take the ordinary prefix, or the first scoped prompt alone when it leads.
			end = max(i, 1)
			break
		}
	}
	q.preparing, q.queued = q.queued[:end:end], q.queued[end:]
	if len(q.queued) == 0 {
		q.queued = nil
	}
	return slices.Clone(q.preparing)
}

func (q *inbox) restoreBatch() {
	q.queued = append(q.preparing, q.queued...)
	q.preparing = nil
}

func (q *inbox) discardBatch() []string {
	ids := q.release(q.preparing)
	q.preparing = nil
	return ids
}

func (q *inbox) discardQueue() []string {
	ids := q.release(q.queued)
	q.queued = nil
	return ids
}

func (q *inbox) release(inputs []Input) []string {
	ids := make([]string, 0, len(inputs))
	for _, in := range inputs {
		if in.RequestID != "" {
			delete(q.reserved, in.RequestID)
			ids = append(ids, in.RequestID)
		}
	}
	// A queued suffix may still share this array after a prompt boundary.
	clear(inputs)
	return ids
}

func (q *inbox) commit() []string {
	ids := q.discardBatch()
	for _, id := range ids {
		delete(q.recent, q.order[q.next])
		q.order[q.next] = id
		q.recent[id] = struct{}{}
		q.next = (q.next + 1) % recentRequestLimit
	}
	return ids
}

func (q *inbox) pending() []Input {
	out := make([]Input, 0, len(q.preparing)+len(q.queued))
	return append(append(out, q.preparing...), q.queued...)
}

func mergeInput(batch []Input) conversation.Message {
	texts := make([]string, 0, len(batch))
	var media []conversation.MediaRef
	origin, sender := batch[0].OriginSessionID, batch[0].Sender
	for _, in := range batch {
		if in.Content != "" {
			texts = append(texts, in.Content)
		}
		if in.Sender != sender {
			sender = conversation.SenderMixed
		}
		media = append(media, in.Media...)
		if in.OriginSessionID != origin {
			origin = ""
		}
	}
	content := strings.Join(texts, "\n")
	return conversation.Message{
		Role: conversation.RoleUser, Content: &content, Media: media, OriginSessionID: origin, Sender: sender,
	}
}
