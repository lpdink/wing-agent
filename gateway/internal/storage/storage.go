// Package storage owns the file and memory representations of session state.
package storage

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"path/filepath"
	"strings"
	"unicode/utf8"
)

var (
	ErrSessionDirMissing  = errors.New("session directory missing")
	ErrInvalidName        = errors.New("invalid storage name")
	ErrInvalidRecord      = errors.New("invalid JSON object")
	ErrSealed             = errors.New("message log sealed")
	ErrRecoveryRequired   = errors.New("history requires tail recovery")
	ErrArchiveConflict    = errors.New("session exists in both live and archive storage")
	ErrArchived           = errors.New("session is archived")
	ErrArchiveUnsupported = errors.New("storage backend does not support archiving")
)

// WriteResult describes what a caller can safely infer about an append batch.
type WriteResult uint8

const (
	NotCommitted WriteResult = iota
	Committed
	Indeterminate
)

// MessageLog reads and appends disk records in physical order. The caller owns
// the record schema, including when to omit nulls and which events to persist.
// Scan presents a fixed prefix and stops if yield returns false. Records passed
// to yield are owned by the caller.
type MessageLog interface {
	Scan(yield func(json.RawMessage) bool) error
	AppendBatch(records []json.RawMessage) (WriteResult, error)
	ReadAux(key string) (json.RawMessage, error)
	WriteAux(key string, data json.RawMessage) error
	DeleteAux(key string) error
	Seal()
}

const (
	maxNameBytes = 128
	historyFile  = "history.jsonl"
	metadataFile = "metadata.json"
	archiveDir   = ".archive"
)

func validName(name string) bool {
	if len(name) == 0 || len(name) > maxNameBytes || !utf8.ValidString(name) ||
		name[0] == '.' || strings.ContainsAny(name, `/\`) || strings.Contains(name, "..") {
		return false
	}
	for _, ch := range name {
		if ch < 0x20 || ch == 0x7f {
			return false
		}
	}
	return true
}

func ValidateSessionID(id string) error {
	if !validName(id) {
		return fmt.Errorf("%w: session id %q", ErrInvalidName, id)
	}
	return nil
}

func ValidateFileName(name string) error {
	if !validName(name) {
		return fmt.Errorf("%w: file name %q", ErrInvalidName, name)
	}
	return nil
}

func suffixedName(name string, counter int) (string, error) {
	ext := filepath.Ext(name)
	candidate := fmt.Sprintf("%s-%d%s", strings.TrimSuffix(name, ext), counter, ext)
	if err := ValidateFileName(candidate); err != nil {
		return "", fmt.Errorf("file name too long to disambiguate: %w", err)
	}
	return candidate, nil
}

func ValidateMediaID(id string) error {
	if len(id) == 64 && strings.Trim(id, "0123456789abcdef") == "" {
		return nil
	}
	return fmt.Errorf("%w: media id %q (expected 64 lowercase hex characters)", ErrInvalidName, id)
}

func auxName(key string) (string, error) {
	if !validName(key) || strings.EqualFold(key, "metadata") {
		return "", fmt.Errorf("%w: auxiliary key %q", ErrInvalidName, key)
	}
	return key + ".json", nil
}

func isJSONObject(raw []byte) bool {
	return len(raw) != 0 && raw[0] == '{' && utf8.Valid(raw) && json.Valid(raw)
}

func validAux(data json.RawMessage) bool {
	return isJSONObject(bytes.Trim(data, " \t\r\n"))
}

func prepareRecords(records []json.RawMessage) ([]json.RawMessage, error) {
	return prepareRecordsContext(context.Background(), records)
}

func prepareRecordsContext(ctx context.Context, records []json.RawMessage) ([]json.RawMessage, error) {
	prepared := make([]json.RawMessage, len(records))
	for i, record := range records {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		record = bytes.Trim(record, " \t\r\n")
		if !isJSONObject(record) || !validUnicodeEscapes(record) {
			return nil, fmt.Errorf("history record %d: %w", i, ErrInvalidRecord)
		}
		var line bytes.Buffer
		if err := json.Compact(&line, record); err != nil {
			return nil, err
		}
		prepared[i] = line.Bytes()
	}
	return prepared, ctx.Err()
}
