package app

import (
	"context"
	"errors"
	"fmt"
	"strconv"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

const uploadFileNameMaxBytes = 128

func (s *sessionTransport) PreflightUpload(ctx context.Context, upload httpapi.Upload) (httpapi.UploadLimit, error) {
	if _, err := s.service.ResolveSession(ctx, upload.SessionID); err != nil {
		return httpapi.UploadLimit{}, sessionFileError(upload.SessionID, err)
	}
	if upload.Kind == httpapi.UploadMedia {
		return httpapi.UploadLimit{MaxBytes: int64(s.config().Values().Images.MaxBytes), TooLarge: media.TooLargeMessage}, nil
	}
	if upload.Name == nil {
		return httpapi.UploadLimit{}, &httpapi.Error{Status: 400, Detail: "file name is required: pass ?name=<basename>"}
	}
	if name := *upload.Name; storage.ValidateFileName(name) != nil {
		return httpapi.UploadLimit{}, &httpapi.Error{
			Status: 400,
			Detail: fmt.Sprintf("invalid file name: %q (expect non-empty UTF-8 encodable name, ≤ %d bytes, no path separator / '..' / control char / leading '.')", name, uploadFileNameMaxBytes),
		}
	}
	return httpapi.UploadLimit{MaxBytes: int64(s.config().Values().Files.MaxBytes), TooLarge: func(size, limit int64) string {
		return fmt.Sprintf("file too large: %s exceeds the %s per-file limit (config files.max_bytes)", media.FormatSize(size), media.FormatSize(limit))
	}}, nil
}

func (s *sessionTransport) UploadMedia(ctx context.Context, upload httpapi.Upload, data []byte) (httpapi.MediaRef, error) {
	ref, err := s.service.UploadMedia(ctx, upload.SessionID, uploadName(upload), data)
	if err != nil {
		return httpapi.MediaRef{}, sessionFileError(upload.SessionID, err)
	}
	return httpapi.MediaRef{ID: ref.ID, MIME: ref.MIME, Bytes: ref.Bytes, Width: ref.Width, Height: ref.Height, Name: ref.Name}, nil
}

func (s *sessionTransport) UploadFile(ctx context.Context, upload httpapi.Upload, data []byte) (httpapi.FileRef, error) {
	name := uploadName(upload)
	ref, err := s.service.UploadFile(ctx, upload.SessionID, name, data)
	if candidate, ok := rejectedCollisionName(err); ok {
		return httpapi.FileRef{}, &httpapi.Error{
			Status: 400,
			Detail: fmt.Sprintf("file name too long to disambiguate: %q is already taken by different bytes, and the suffixed name %q exceeds the %d byte limit",
				name, candidate, uploadFileNameMaxBytes),
		}
	}
	return httpapi.FileRef{Name: ref.Name, Path: nonemptyString(ref.Path), Bytes: int64(ref.Bytes)}, sessionFileError(upload.SessionID, err)
}

func rejectedCollisionName(err error) (string, bool) {
	if !errors.Is(err, storage.ErrInvalidName) {
		return "", false
	}
	// The store reports the name it tried inside its wrapped validation error.
	prefix := "file name too long to disambiguate: " + storage.ErrInvalidName.Error() + ": file name "
	quoted, ok := strings.CutPrefix(err.Error(), prefix)
	if !ok {
		return "", false
	}
	candidate, err := strconv.Unquote(quoted)
	return candidate, err == nil && len(candidate) > uploadFileNameMaxBytes
}

func (s *sessionTransport) ResolveMediaSession(ctx context.Context, id string) (httpapi.MediaReader, error) {
	canonical, err := s.service.ResolveSession(ctx, id)
	if err != nil {
		return nil, sessionFileError(id, err)
	}
	return func(ctx context.Context, mediaID httpapi.MediaID) ([]byte, error) {
		data, err := s.service.ReadMedia(ctx, canonical, mediaID.String())
		return data, sessionFileError(id, err)
	}, nil
}

func sessionFileError(id string, err error) error {
	switch {
	case errors.Is(err, session.ErrArchived):
		return &httpapi.Error{Status: 404, Code: "session_archived", Detail: fmt.Sprintf("session %q is archived; restore it before use", id)}
	case errors.Is(err, storage.ErrSessionDirMissing):
		return sessionError(session.ErrNotFound)
	case errors.Is(err, session.ErrInvalidInput):
		return &httpapi.Error{Status: 400, Detail: strings.TrimPrefix(err.Error(), session.ErrInvalidInput.Error()+": ")}
	default:
		return sessionError(err)
	}
}

func uploadName(upload httpapi.Upload) string {
	if upload.Name == nil {
		return ""
	}
	return *upload.Name
}
