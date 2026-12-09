package settings

import (
	"crypto/sha256"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"sync"
)

const AbsentFingerprint = "absent"

func Fingerprint(raw []byte) string {
	return fmt.Sprintf("%x", sha256.Sum256(raw))
}

// Document is the masked, sparse projection of the current config file.
type Document struct {
	Values      map[string]any         `json:"values"`
	Secrets     map[string]SecretState `json:"secrets"`
	Fingerprint string                 `json:"fingerprint"`
	Problems    []Problem              `json:"problems"`
	ConfigPath  string                 `json:"config_path"`
}

type diskDocument struct {
	values      map[string]any
	extra       []extraKey
	fingerprint string
	raw         []byte
	parseError  error
}

func readDisk(path string) (diskDocument, error) {
	data, err := os.ReadFile(path)
	if errors.Is(err, fs.ErrNotExist) {
		return diskDocument{values: map[string]any{}, fingerprint: AbsentFingerprint}, nil
	}
	if err != nil {
		return diskDocument{}, err
	}
	disk := diskDocument{raw: data, fingerprint: Fingerprint(data), values: map[string]any{}}
	mapping, err := parseConfig(data)
	if err != nil {
		disk.parseError = err
	} else {
		disk.values = splitKnown(catalog, mapping, "", &disk.extra).(map[string]any)
	}
	return disk, nil
}

// ReadDocument reads the editor view and fingerprint. Invalid YAML remains readable as a problem.
func ReadDocument(path string) (Document, error) {
	disk, err := readDisk(path)
	if err != nil {
		return Document{}, err
	}
	view := Document{
		Values: map[string]any{}, Secrets: map[string]SecretState{},
		Fingerprint: disk.fingerprint, ConfigPath: path,
	}
	if disk.parseError != nil {
		view.Problems = []Problem{documentProblem(disk.parseError.Error())}
		return view, nil
	}
	_, view.Problems = Validate(disk.values)
	view.Values = mask(catalog, disk.values, "", view.Secrets).(map[string]any)
	return view, nil
}

// Store serializes writes to one config path. Construct one Store per application.
type Store struct {
	path string
	mu   sync.Mutex
}

func NewStore(path string) *Store { return &Store{path: path} }

func (s *Store) ReadDocument() (Document, error) { return ReadDocument(s.path) }

// ConflictError carries the current disk fingerprint for optimistic saves.
type ConflictError struct {
	Fingerprint string
}

func (e *ConflictError) Error() string {
	return fmt.Sprintf("config.yaml changed on disk (current fingerprint: %s)", e.Fingerprint)
}

// SaveResult describes the disk transaction. The application owns reload and setup transitions.
type SaveResult struct {
	OK              bool      `json:"ok"`
	Fingerprint     string    `json:"fingerprint"`
	Problems        []Problem `json:"problems"`
	Changed         []string  `json:"changed"`
	RestartRequired []string  `json:"restart_required"`
	BackupPath      *string   `json:"backup_path"`
	Warnings        []string  `json:"warnings"`
	Config          *Config   `json:"-"`
}

const unparseableConfigWarning = "原配置文件无法解析，其中的密钥无法保留，请重新填写"

// Save replaces the sparse document and returns the validated effective snapshot.
// Decode JSON edits with Decoder.UseNumber to preserve integer and floating-point inputs.
func (s *Store) Save(document map[string]any, base *string) (SaveResult, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	disk, err := readDisk(s.path)
	if err != nil {
		return SaveResult{}, err
	}
	if base != nil && *base != disk.fingerprint {
		return SaveResult{}, &ConflictError{Fingerprint: disk.fingerprint}
	}
	result := SaveResult{
		Fingerprint: disk.fingerprint, Problems: []Problem{}, Changed: []string{},
		RestartRequired: []string{}, Warnings: []string{},
	}
	if disk.parseError != nil {
		result.Warnings = append(result.Warnings, unparseableConfigWarning)
	}
	incoming := resolveSecrets(catalog, document, disk.values, "", &result.Warnings).(map[string]any)
	_, result.Problems = Validate(incoming)
	if len(result.Problems) > 0 {
		return result, nil
	}
	encoded := []byte(emitConfig(incoming, disk.extra))
	parsed, err := parseConfig(encoded)
	if err != nil {
		return SaveResult{}, fmt.Errorf("render config.yaml: %w", err)
	}
	written := splitKnown(catalog, parsed, "", nil).(map[string]any)
	config, problems := Validate(written)
	if len(problems) > 0 {
		return SaveResult{}, errors.New("render config.yaml: merged document is invalid")
	}
	// An editor can change the file while validation runs. Recheck immediately before the writes.
	currentRaw, err := os.ReadFile(s.path)
	if err != nil && !errors.Is(err, fs.ErrNotExist) {
		return SaveResult{}, err
	}
	currentFP := AbsentFingerprint
	if err == nil {
		currentFP = Fingerprint(currentRaw)
	}
	if currentFP != disk.fingerprint {
		return SaveResult{}, &ConflictError{Fingerprint: currentFP}
	}
	if disk.fingerprint != AbsentFingerprint {
		backup := s.path + ".bak"
		if err := atomicWrite(backup, disk.raw); err != nil {
			return SaveResult{}, err
		}
		result.BackupPath = &backup
	}
	if err := atomicWrite(s.path, encoded); err != nil {
		return SaveResult{}, err
	}
	result.OK = true
	result.Config = config
	result.Fingerprint = Fingerprint(encoded)
	diff(catalog, disk.values, written, "", &result)
	return result, nil
}

func diff(node *SettingNode, old, next any, path string, result *SaveResult) {
	switch node.Kind {
	case "object":
		oldObject, oldOK := old.(map[string]any)
		nextObject, nextOK := next.(map[string]any)
		if (oldOK || old == missing) && (nextOK || next == missing) {
			for _, child := range node.Children {
				diff(child, getField(oldObject, child.Key), getField(nextObject, child.Key), childPath(path, child.Key), result)
			}
			return
		}
	case "list":
		oldList, oldOK := old.([]any)
		nextList, nextOK := next.([]any)
		if (oldOK || old == missing) && (nextOK || next == missing) {
			for index := range max(len(oldList), len(nextList)) {
				diff(node.Element, getIndex(oldList, index), getIndex(nextList, index), indexPath(path, index), result)
			}
			return
		}
	}
	if !equalValues(old, next) {
		result.Changed = append(result.Changed, path)
		if node.Apply == "restart" && node.Kind != "object" && node.Kind != "list" {
			result.RestartRequired = append(result.RestartRequired, path)
		}
	}
}
