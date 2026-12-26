package session

import (
	"context"
	"regexp"
	"strings"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func validateTitle(title string) error {
	if !utf8.ValidString(title) {
		return invalidf("session title must be UTF-8 encodable (lone surrogates are not valid UTF-8)")
	}
	if strings.TrimSpace(title) == "" {
		return invalidf("session title must not be blank")
	}
	if utf8.RuneCountInString(title) > 100 {
		return invalidf("session title must be at most 100 characters")
	}
	_, size := utf8.DecodeLastRuneInString(title)
	if strings.ContainsFunc(title, func(r rune) bool { return r < 0x20 || r == 0x7f }) ||
		strings.ContainsAny(title[:len(title)-size], "\u0085\u2028\u2029") {
		return invalidf("session title must be a single line (no line breaks or control characters)")
	}
	return nil
}

var requestIDPattern = regexp.MustCompile(`^[A-Za-z0-9_-]{1,64}$`)

func validateInput(in Input) error {
	if !requestIDPattern.MatchString(in.RequestID) {
		return invalidf("request_id must be 1–64 ASCII letters, digits, underscores or hyphens")
	}
	if !utf8.ValidString(in.Content) {
		return invalidf("content must be UTF-8 encodable (lone surrogates are not valid UTF-8)")
	}
	if in.OriginSessionID != "" || in.OriginProvided {
		if err := validateID(in.OriginSessionID, "origin session id"); err != nil {
			return err
		}
		if in.Sender != conversation.SenderWake && strings.ContainsFunc(in.OriginSessionID, conversation.OriginRequiresEscape) {
			return invalidf("invalid origin session id: %q (must stay on one line: no Unicode line/paragraph separator or format character)", in.OriginSessionID)
		}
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

// ReadWorkspace resolves existing live metadata without hydrating its history.
func (s *Service) ReadWorkspace(ctx context.Context, id string) (*string, error) {
	key, store, err := s.resolve(id)
	owner := s.owner(key)
	if err != nil {
		return nil, err
	}
	if owner != nil {
		return invoke(ctx, owner, func(st *state) (*string, error) {
			return copyPtr(st.managed.metadata.Workspace), nil
		})
	}
	meta, err := store.LoadMetadata(key)
	return value(meta).Workspace, err
}

func (s *Service) UploadMedia(ctx context.Context, id, name string, data []byte) (conversation.MediaRef, error) {
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return conversation.MediaRef{}, err
	}
	defer reservation.release()
	key, store, err := reservation.target.id, reservation.target.store, reservation.target.err
	if err != nil {
		return conversation.MediaRef{}, err
	}
	cfg, err := s.config()
	if err != nil {
		return conversation.MediaRef{}, err
	}
	images := cfg.Values().Images
	ref, err := media.UploadImageRefWithLimits(data, int64(images.MaxBytes), int64(images.MaxEdge), name)
	if err != nil {
		return conversation.MediaRef{}, invalidf("%s", err)
	}
	return ref, store.WriteMedia(key, ref.ID, data)
}

func (s *Service) ReadMedia(_ context.Context, id, mediaID string) ([]byte, error) {
	if storage.ValidateMediaID(mediaID) != nil {
		return nil, notFound(id)
	}
	key, store, err := s.resolve(id)
	if err != nil {
		return nil, err
	}
	return store.ReadMedia(key, mediaID)
}

func (s *Service) UploadFile(ctx context.Context, id, name string, data []byte) (storage.FileRef, error) {
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return storage.FileRef{}, err
	}
	defer reservation.release()
	key, store, err := reservation.target.id, reservation.target.store, reservation.target.err
	if err != nil {
		return storage.FileRef{}, err
	}
	if err := storage.ValidateFileName(name); err != nil {
		return storage.FileRef{}, invalidf("%s", err)
	}
	if len(data) == 0 {
		return storage.FileRef{}, invalidf("empty request body: expected file bytes")
	}
	cfg, err := s.config()
	if err != nil {
		return storage.FileRef{}, err
	}
	if limit := cfg.Values().Files.MaxBytes; len(data) > limit {
		return storage.FileRef{}, invalidf("file too large: %s exceeds the %s per-file limit (config files.max_bytes)", media.FormatSize(int64(len(data))), media.FormatSize(int64(limit)))
	}
	return store.WriteFile(key, name, data)
}
