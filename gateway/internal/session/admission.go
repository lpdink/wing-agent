package session

import (
	"context"
	"regexp"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

var requestIDPattern = regexp.MustCompile(`^[A-Za-z0-9_-]{1,64}$`)

func validateInput(in Input) error {
	if !requestIDPattern.MatchString(in.RequestID) {
		return invalidf("request_id must be 1–64 ASCII letters, digits, underscores or hyphens")
	}
	if !utf8.ValidString(in.Content) {
		return invalidf("content must be UTF-8 encodable (lone surrogates are not valid UTF-8)")
	}
	if in.OriginSessionID != "" {
		return validateID(in.OriginSessionID, "origin session id")
	}
	return nil
}

func (st *state) validateMedia(refs []conversation.MediaRef) error {
	for _, ref := range refs {
		if err := storage.ValidateMediaID(ref.ID); err != nil {
			return invalidf("invalid media reference: %s", err)
		}
		switch ref.MIME {
		case "image/gif", "image/jpeg", "image/png", "image/webp":
		default:
			return invalidf("unsupported media reference mime %q for id=%q (supported: ['image/gif', 'image/jpeg', 'image/png', 'image/webp'])", ref.MIME, ref.ID)
		}
		for _, field := range []struct {
			name string
			num  int64
			max  int64
		}{{"width", ref.Width, 1<<32 - 1}, {"height", ref.Height, 1<<32 - 1}, {"bytes", ref.Bytes, 1<<53 - 1}} {
			if field.num < 0 || field.num > field.max {
				return invalidf("media reference %s must be in 0..%d", field.name, field.max)
			}
		}
		exists, err := st.managed.store.MediaExists(st.managed.id, ref.ID)
		if err != nil {
			return err
		}
		if !exists {
			return invalidf("media reference not found in session %q: id=%q (upload the media object before referencing it)", st.managed.id, ref.ID)
		}
	}
	return nil
}

// MediaAccess grants an execution scoped access to its media objects.
type MediaAccess struct {
	store Backend
	id    string
}

func (m MediaAccess) Read(ctx context.Context, id string) ([]byte, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return m.store.ReadMedia(m.id, id)
}

func (m MediaAccess) Path(ctx context.Context, id string) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	return m.store.MediaPath(m.id, id)
}

func (m MediaAccess) WriteMedia(ctx context.Context, id string, data []byte) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	return m.store.WriteMedia(m.id, id, data)
}
