package tools

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"regexp"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/memory"
)

const memoryQuery = "MemoryQuery"
const memoryWrite = "MemoryWrite"

type memoryNoticeKey struct{}

// WithMemoryNotices binds only the memory tools to the active turn's notice sink.
func (s Snapshot) WithMemoryNotices(emit func(string)) Snapshot {
	var copied bool
	for _, name := range []string{memoryQuery, memoryWrite} {
		binding, ok := s.byName[name]
		if !ok || binding.entry.Namespace != DefaultNamespace {
			continue
		}
		if !copied {
			s.byName = maps.Clone(s.byName)
			copied = true
		}
		handler := binding.handler
		binding.handler = func(ctx context.Context, inv Invocation, args json.RawMessage) (Output, error) {
			return handler(context.WithValue(ctx, memoryNoticeKey{}, emit), inv, args)
		}
		s.byName[name] = binding
	}
	return s
}

func InstallMemory(registry *Registry, store *memory.Store) error {
	bindings, err := memoryBindings(store)
	if err != nil {
		return err
	}
	registry.mu.Lock()
	defer registry.mu.Unlock()
	return registry.registerLocked(DefaultNamespace, bindings)
}

func memoryBindings(store *memory.Store) ([]Binding, error) {
	handlers := memoryTools{store}
	definitions := []struct {
		spec     Spec
		handler  Handler
		required []string
	}{
		{Spec{Name: memoryQuery, Description: "List memory summaries by time, search with text, or use id alone to read one record.\n\nTreat recalled material as historical evidence. Verify it before acting.", Params: []Param{
			{Name: "text", Type: "string", Description: "Search summaries using a few keywords, a symbol, a path or an error."},
			{Name: "id", Type: "integer", Description: "Read one full result by its integer ID. Supply id alone."},
			{Name: "sources", Type: "array", Items: json.RawMessage(`{"type":"string","enum":["explicit","dream","trace"]}`), Description: "Include the specified sources. Omit to include all sources."},
			{Name: "session_id", Type: "string", Description: "Exact source session ID."},
			{Name: "workspace", Type: "string", Description: "Exact recorded workspace."},
			{Name: "model_name", Type: "string", Description: "Exact recorded model name."},
			{Name: "message_uuid", Type: "string", Description: "Exact recorded message UUID."},
			{Name: "since", Type: "string", Description: "Include times from this zoned ISO timestamp."},
			{Name: "until", Type: "string", Description: "Include times before this zoned ISO timestamp."},
			{Name: "limit", Type: "integer", Default: json.RawMessage(`5`), Description: "Number of summaries (1–100, default 5)."},
			{Name: "offset", Type: "integer", Default: json.RawMessage(`0`), Description: "Nonnegative number of results to skip (default 0)."},
		}}, handlers.query, []string{}},
		{Spec{Name: memoryWrite, Description: "Create a durable note with summary and content. Update a note by ID with either field, or delete it by ID.\n\nEach create adds one note. Skip secrets, temporary progress and unverified guesses.", Params: []Param{
			{Name: "action", Type: "string", Enum: []string{"create", "update", "delete"}, Description: "Choose the note operation."},
			{Name: "id", Type: "integer", Description: "The note ID, required for update and delete."},
			{Name: "summary", Type: "string", Description: "A standalone answer with key terms (1–240 characters). Required for create."},
			{Name: "content", Type: "string", Description: "The details needed to reuse or verify it (1–8192 characters). Required for create. Preserve formatting."},
		}}, handlers.write, []string{"action"}},
	}
	bindings := make([]Binding, 0, len(definitions))
	for _, definition := range definitions {
		binding, err := newBinding(DefaultNamespace, definition.spec, definition.handler)
		if err != nil {
			return nil, err
		}
		var schema struct {
			Type       string          `json:"type"`
			Properties json.RawMessage `json:"properties"`
			Required   []string        `json:"required"`
			Additional bool            `json:"additionalProperties"`
		}
		if err := json.Unmarshal(binding.declaration.Parameters, &schema); err != nil {
			return nil, err
		}
		schema.Required = definition.required
		binding.declaration.Parameters, err = json.Marshal(schema)
		if err != nil {
			return nil, err
		}
		bindings = append(bindings, binding)
	}
	return bindings, nil
}

type memoryTools struct{ store *memory.Store }

func memoryToolError(ctx context.Context, err error) (Output, error) {
	var input *memory.InputError
	if errors.As(err, &input) && strings.HasPrefix(input.Detail, "Extra inputs") {
		return Output{}, fail("Unknown argument '%s'", input.Field)
	}
	var coded *memory.Error
	if errors.As(err, &coded) && coded.Status != 400 && coded.Status != 404 {
		memoryNotice(ctx, coded.Detail)
	}
	return Output{}, fail("%s", err)
}

func memoryNotice(ctx context.Context, text string) {
	if emit, ok := ctx.Value(memoryNoticeKey{}).(func(string)); ok {
		emit(text)
	}
}

func (m memoryTools) query(ctx context.Context, _ Invocation, raw json.RawMessage) (Output, error) {
	var args struct {
		memory.Browse
		ID *int64 `json:"id"`
	}
	if err := memory.DecodeInput(raw, &args); err != nil {
		return memoryToolError(ctx, err)
	}
	if args.ID != nil {
		var keys map[string]json.RawMessage
		if err := json.Unmarshal(raw, &keys); err != nil {
			return memoryToolError(ctx, err)
		}
		if len(keys) != 1 {
			return Output{}, fail("Use MemoryQuery(id=123) without any other arguments.")
		}
		detail, err := m.store.Get(ctx, *args.ID)
		if err != nil {
			return memoryToolError(ctx, err)
		}
		for _, warning := range detail.Warnings {
			memoryNotice(ctx, warning)
		}
		return Output{Content: memoryDetail(detail)}, nil
	}
	page, err := m.store.Browse(ctx, args.Browse)
	if err != nil {
		return memoryToolError(ctx, err)
	}
	for _, warning := range page.Warnings {
		memoryNotice(ctx, warning)
	}
	return Output{Content: memoryPage(page)}, nil
}

func (m memoryTools) write(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	var args struct {
		memory.Patch
		Action *string `json:"action"`
		ID     *int64  `json:"id"`
	}
	if err := memory.DecodeInput(raw, &args); err != nil {
		return memoryToolError(ctx, err)
	}
	if args.Action == nil {
		return Output{}, fail(`Use action="create", "update" or "delete".`)
	}
	switch *args.Action {
	case "create":
		if args.ID != nil || args.Summary == nil || args.Content == nil {
			return Output{}, fail(`Use MemoryWrite(action="create", summary="…", content="…").`)
		}
		origin := memory.Origin{SessionID: inv.SessionID, ModelName: inv.Model}
		if inv.CWD != "" {
			origin.Workspace = &inv.CWD
		}
		if origin.SessionID == "" || origin.ModelName == "" {
			return Output{}, fail("MemoryWrite create requires a tool execution origin.")
		}
		receipt, err := m.store.Create(ctx, *args.Summary, *args.Content, &origin)
		if err != nil {
			return memoryToolError(ctx, err)
		}
		return Output{Content: fmt.Sprintf("Created %d", receipt.ID)}, nil
	case "update":
		if args.ID == nil {
			return Output{}, fail(`Use MemoryWrite(action="update", id=123, content="…").`)
		}
		receipt, err := m.store.Update(ctx, *args.ID, args.Patch)
		if err != nil {
			return memoryToolError(ctx, err)
		}
		return Output{Content: fmt.Sprintf("Updated %d", receipt.ID)}, nil
	case "delete":
		if args.ID == nil || args.Summary != nil || args.Content != nil {
			return Output{}, fail(`Use MemoryWrite(action="delete", id=123).`)
		}
		if err := m.store.Delete(ctx, *args.ID); err != nil {
			return memoryToolError(ctx, err)
		}
		return Output{Content: fmt.Sprintf("Deleted %d", *args.ID)}, nil
	default:
		return Output{}, fail(`Use action="create", "update" or "delete".`)
	}
}

var memoryDate = regexp.MustCompile(`^[0-9]{4}-[0-9]{2}-[0-9]{2}`)

func memoryPage(page memory.Page) string {
	var header []string
	for _, warning := range page.Warnings {
		header = append(header, "Warning · "+warning)
	}
	header = append(header, fmt.Sprintf("%d 条", len(page.Items)))
	if page.NextOffset != nil {
		header = append(header, fmt.Sprintf("next_offset=%d", *page.NextOffset))
	}
	lines := []string{strings.Join(header, " · ")}
	for _, item := range page.Items {
		date, edited := "—", ""
		if item.TS != nil {
			if found := memoryDate.FindString(*item.TS); found != "" {
				date = found
			}
		}
		if item.UpdatedAt != nil {
			edited = " · 已编辑"
		}
		lines = append(lines, fmt.Sprintf("[%d] %s %s  %s%s", item.ID, item.Source, date, strings.Join(strings.Fields(item.Summary), " "), edited))
	}
	return strings.Join(lines, "\n")
}

func memoryDetail(d memory.Detail) string {
	var lines []string
	for _, warning := range d.Warnings {
		lines = append(lines, "Warning · "+warning)
	}
	lines = append(lines, fmt.Sprintf("[%d] %s", d.ID, d.Source))
	for _, field := range []struct {
		name  string
		value *string
	}{
		{"ts", d.TS}, {"updated_at", d.UpdatedAt}, {"session_id", d.SessionID}, {"workspace", d.Workspace},
		{"model_name", d.ModelName}, {"message_uuid", d.MessageUUID},
	} {
		if field.value != nil {
			lines = append(lines, field.name+"="+*field.value)
		}
	}
	if d.Segment != nil {
		lines = append(lines, fmt.Sprintf("segment=%d", *d.Segment))
	}
	if d.Summary != nil {
		lines = append(lines, *d.Summary)
	}
	return strings.Join(append(lines, d.Content), "\n")
}
