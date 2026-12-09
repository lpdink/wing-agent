package app

import (
	"context"
	"fmt"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func (s *sessionTransport) PreflightUpload(ctx context.Context, upload httpapi.Upload) (httpapi.UploadLimit, error) {
	if _, err := s.service.ResolveSession(ctx, upload.SessionID); err != nil {
		return httpapi.UploadLimit{}, sessionError(err)
	}
	config := s.config().Values()
	if upload.Kind == httpapi.UploadMedia {
		return httpapi.UploadLimit{MaxBytes: int64(config.Images.MaxBytes), TooLarge: media.TooLargeMessage}, nil
	}
	name := uploadName(upload)
	if err := storage.ValidateFileName(name); err != nil {
		return httpapi.UploadLimit{}, &httpapi.Error{Status: 400, Detail: err.Error()}
	}
	return httpapi.UploadLimit{MaxBytes: int64(config.Files.MaxBytes), TooLarge: func(size, limit int64) string {
		return fmt.Sprintf("file too large: %s exceeds the %s per-file limit (config files.max_bytes)", media.FormatSize(size), media.FormatSize(limit))
	}}, nil
}

func (s *sessionTransport) UploadMedia(ctx context.Context, upload httpapi.Upload, data []byte) (httpapi.MediaRef, error) {
	ref, err := s.service.UploadMedia(ctx, upload.SessionID, uploadName(upload), data)
	if err != nil {
		return httpapi.MediaRef{}, sessionError(err)
	}
	return httpapi.MediaRef{ID: ref.ID, MIME: ref.MIME, Bytes: ref.Bytes, Width: ref.Width, Height: ref.Height, Name: ref.Name}, nil
}

func (s *sessionTransport) UploadFile(ctx context.Context, upload httpapi.Upload, data []byte) (httpapi.FileRef, error) {
	ref, err := s.service.UploadFile(ctx, upload.SessionID, uploadName(upload), data)
	return httpapi.FileRef{Name: ref.Name, Path: nonemptyString(ref.Path), Bytes: int64(ref.Bytes)}, sessionError(err)
}

func (s *sessionTransport) ResolveMediaSession(ctx context.Context, id string) (httpapi.MediaReader, error) {
	canonical, err := s.service.ResolveSession(ctx, id)
	if err != nil {
		return nil, sessionError(err)
	}
	return func(ctx context.Context, mediaID httpapi.MediaID) ([]byte, error) {
		data, err := s.service.ReadMedia(ctx, canonical, mediaID.String())
		return data, sessionError(err)
	}, nil
}

func uploadName(upload httpapi.Upload) string {
	if upload.Name == nil {
		return ""
	}
	return *upload.Name
}
