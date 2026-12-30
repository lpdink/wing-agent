package storage

import (
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"os"
	"strings"
)

// Alternate slots so an abandoned candidate cannot overwrite the snapshot
// named by committed metadata. CommitBinding publishes the pointer and reminder.
const (
	toolSlotA = "tool-window-a"
	toolSlotB = "tool-window-b"
)

func validToolSnapshot(id string) bool {
	return len(id) == 1+2*sha256.Size && (id[0] == 'a' || id[0] == 'b') && strings.Trim(id[1:], "0123456789abcdef") == ""
}

func (m Metadata) toolSlot() string {
	if m.ToolSnapshot != "" && m.ToolSnapshot[0] == 'b' {
		return toolSlotB
	}
	return toolSlotA
}

func (m *Metadata) StageTools(log MessageLog, data json.RawMessage) error {
	slot := byte('a')
	if m.ToolSnapshot != "" && m.toolSlot() == toolSlotA {
		slot = 'b'
	}
	m.ToolSnapshot = fmt.Sprintf("%c%x", slot, sha256.Sum256(data))
	// A fork publishes the snapshot inside its staged directory.
	if log == nil {
		return nil
	}
	return log.WriteAux(m.toolSlot(), data)
}

func (m Metadata) ReadTools(log MessageLog) (json.RawMessage, error) {
	if !validToolSnapshot(m.ToolSnapshot) {
		return nil, ErrMetadataUnavailable
	}
	data, err := log.ReadAux(m.toolSlot())
	if err != nil {
		return nil, fmt.Errorf("%w: tool snapshot: %w", ErrMetadataUnavailable, err)
	}
	if len(data) == 0 || fmt.Sprintf("%x", sha256.Sum256(data)) != m.ToolSnapshot[1:] {
		return nil, fmt.Errorf("%w: missing or corrupt tool snapshot", ErrMetadataUnavailable)
	}
	return data, nil
}

func checkToolSlot(path string) error {
	file, err := openMetadataFile(path, os.OpenFile)
	if err != nil {
		return err
	}
	return file.Close()
}
