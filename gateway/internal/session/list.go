package session

import (
	"cmp"
	"context"
	"errors"
	"fmt"
	"io/fs"
	"slices"
	"syscall"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

var ErrListUnavailable = errors.New("session list temporarily unavailable")

type ListFilter struct {
	Statuses []string
	Tags     []string
	Parent   *string
}

type Row struct {
	ID              string                     `json:"id"`
	Name            *string                    `json:"name"`
	TemplateName    *string                    `json:"template_name"`
	Workspace       *string                    `json:"workspace"`
	ParentSessionID *string                    `json:"parent_session_id"`
	CreatedAt       *string                    `json:"created_at"`
	LastInteraction *string                    `json:"last_interaction"`
	LastTurnEnd     *string                    `json:"last_turn_end"`
	LastTurnSubtype *string                    `json:"last_turn_subtype"`
	Status          string                     `json:"status"`
	Tags            []string                   `json:"tags"`
	TagMeta         map[string]storage.TagMeta `json:"tag_meta"`
	ModelID         *string                    `json:"model_id"`
	ModelName       string                     `json:"model_name"`
	ProviderName    string                     `json:"provider_name"`
	DisplayName     *string                    `json:"model_display_name"`
	SortTime        float64                    `json:"-"`
}

func (s *Service) List(ctx context.Context, filter ListFilter) ([]Row, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	for _, status := range filter.Statuses {
		if !slices.Contains([]string{"idle", "working", "waiting", "inactive"}, status) {
			return nil, invalidf("invalid session status %q", status)
		}
	}
	if _, err := normalizeTags(filter.Tags); err != nil {
		return nil, err
	}
	if filter.Parent != nil {
		if err := validateID(*filter.Parent, "parent session id"); err != nil {
			return nil, err
		}
	}
	config, err := s.config()
	if err != nil {
		return nil, err
	}
	rows := make([]Row, 0)
	if filter.Statuses != nil && len(filter.Statuses) == 0 {
		return rows, nil
	}
	activeOnly := filter.Statuses != nil && !slices.Contains(filter.Statuses, "inactive")
	seen := make(map[string]bool)
	owners := s.ownersByID()
	for _, backend := range []Backend{s.options.File, s.memory} {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		var ids []string
		if activeOnly {
			for id, owner := range owners {
				if listBackendMatches(owner, backend, s.memory) {
					ids = append(ids, id)
				}
			}
			if len(ids) == 0 {
				continue
			}
		}
		summaries, err := readListSummaries(ctx, backend, ids)
		if err != nil {
			return nil, err
		}
		for _, summary := range summaries {
			if err := ctx.Err(); err != nil {
				return nil, err
			}
			owner := owners[summary.ID]
			if seen[summary.ID] || !listBackendMatches(owner, backend, s.memory) {
				continue
			}
			row, err := listRow(ctx, config, summary, owner)
			if err != nil {
				return nil, err
			}
			seen[summary.ID] = true
			if row != nil && filter.matches(*row) {
				rows = append(rows, *row)
			}
		}
	}
	slices.SortFunc(rows, func(a, b Row) int {
		return cmp.Or(
			cmp.Compare(statusOrder(a.Status), statusOrder(b.Status)),
			cmp.Compare(b.SortTime, a.SortTime),
			cmp.Compare(a.ID, b.ID),
		)
	})
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return rows, nil
}

// Only the service-owned memory pointer is guaranteed comparable. Unowned
// keys may be read from either backend, in file-first order.
func listBackendMatches(owner *Session, backend, memory Backend) bool {
	return owner == nil || (owner.managed.store == memory) == (backend == memory)
}

func (s *Service) ownersByID() map[string]*Session {
	owners := make(map[string]*Session)
	for _, owner := range s.owners() {
		owners[owner.id] = owner
	}
	return owners
}

// ReadListRows returns one slot per exact notification key. Missing and hidden rows are nil.
func (s *Service) ReadListRows(ctx context.Context, ids []string) ([]*Row, error) {
	if err := ctx.Err(); err != nil || len(ids) == 0 {
		return nil, err
	}
	owners := make([]*Session, len(ids))
	s.mu.Lock()
	for i, id := range ids {
		owners[i] = s.loaded[id]
	}
	s.mu.Unlock()
	summaries, err := readListBatch(ctx, ids, owners, s.options.File, s.memory)
	if err != nil {
		return nil, err
	}
	rows := make([]*Row, len(ids))
	if len(summaries) == 0 {
		return rows, nil
	}
	cfg, err := s.config()
	if err != nil {
		return nil, err
	}
	for i, id := range ids {
		summary := summaries[id]
		if summary == nil {
			continue
		}
		rows[i], err = listRow(ctx, cfg, *summary, owners[i])
		if cancelErr := ctx.Err(); cancelErr != nil {
			return nil, cancelErr
		}
		if err != nil {
			return nil, err
		}
	}
	return rows, nil
}

// An owner reserves its key even without a summary. Otherwise the first summary
// wins before visibility filtering, so a hidden file row still shadows memory.
func readListBatch(ctx context.Context, ids []string, owners []*Session, file, memory Backend) (map[string]*storage.Summary, error) {
	byID := make(map[string]*storage.Summary, len(ids))
	for _, backend := range []Backend{file, memory} {
		selected := make([]string, 0, len(ids))
		for i, id := range ids {
			if !listBackendMatches(owners[i], backend, memory) {
				continue
			}
			if byID[id] == nil && storage.ValidateSessionID(id) == nil {
				selected = append(selected, id)
			}
		}
		if len(selected) == 0 {
			continue
		}
		summaries, err := readListSummaries(ctx, backend, selected)
		if err != nil {
			return nil, err
		}
		for i := range summaries {
			id := summaries[i].ID
			if !slices.Contains(selected, id) || byID[id] != nil {
				return nil, ErrListUnavailable
			}
			byID[id] = &summaries[i]
		}
	}
	return byID, nil
}

func readListSummaries(ctx context.Context, backend Backend, ids []string) ([]storage.Summary, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	rows, err := backend.ReadSummaries(ctx, ids)
	if cancelErr := ctx.Err(); cancelErr != nil {
		return nil, cancelErr
	}
	if listPathUnavailable(backend, err) {
		return nil, nil
	}
	if err != nil {
		return nil, fmt.Errorf("%w: %w", ErrListUnavailable, err)
	}
	return rows, nil
}

func listPathUnavailable(backend Backend, err error) bool {
	return backend.Durable() && !errors.Is(err, storage.ErrSessionSummaryRead) &&
		(errors.Is(err, fs.ErrNotExist) || errors.Is(err, fs.ErrPermission) ||
			errors.Is(err, syscall.ENOTDIR) || errors.Is(err, syscall.ELOOP))
}

func listRow(ctx context.Context, config *settings.Config, summary storage.Summary, owner *Session) (*Row, error) {
	meta := summary.Metadata
	name := meta.SessionName
	if value(name) == "" {
		name = summary.FirstUserMessage
	}
	tags := cleanTags(meta.Tags)
	if value(name) == "" && len(tags) == 0 {
		return nil, nil
	}
	model, ok := recordedModel(config, meta)
	if !ok {
		template, found := config.LookupAgent(value(meta.TemplateName))
		if !found {
			template = config.DefaultAgent()
		}
		model, _ = config.LookupModel(template.Model)
	}
	status := "inactive"
	if owner != nil {
		type runtimeRow struct {
			status string
			model  settings.ModelRef
		}
		running, err := invoke(ctx, owner, func(st *state) (runtimeRow, error) {
			return runtimeRow{st.status(), st.managed.binding.model}, nil
		})
		if err == nil {
			status, model = running.status, running.model
		} else if !errors.Is(err, ErrClosed) {
			return nil, err
		}
	}
	var createdAt *string
	if meta.Creation != nil {
		createdAt = nonempty(meta.Creation.CreatedAt)
	}
	return &Row{
		ID: summary.ID, Name: name, TemplateName: meta.TemplateName, Workspace: meta.Workspace, ParentSessionID: meta.ParentSessionID,
		CreatedAt: createdAt, LastInteraction: meta.LastInteraction, LastTurnEnd: meta.LastTurnEnd, LastTurnSubtype: meta.LastTurnSubtype,
		Status: status, Tags: tags, TagMeta: cleanTagMeta(meta.TagMeta, tags), ModelID: nonempty(model.ID),
		ModelName: model.Name, ProviderName: model.ProviderName,
		DisplayName: modelDisplayName(config, model.ProviderName, model.Name),
		SortTime:    sessionSortTime(summary.ID, meta.LastInteraction, createdAt),
	}, nil
}

func modelDisplayName(config *settings.Config, providerName, modelName string) *string {
	provider, _ := config.LookupProvider(providerName)
	spec, _ := provider.LookupModel(modelName)
	return spec.VisibleDisplayName()
}

func sessionSortTime(id string, interaction, createdAt *string) float64 {
	epoch, ok := sessionEpoch("", interaction, time.Local)
	if !ok {
		epoch, ok = sessionEpoch(id, createdAt, time.Local)
	}
	if !ok {
		return 0
	}
	return float64(epoch.UnixMicro()) / 1e6
}

func (f ListFilter) matches(row Row) bool {
	if f.Statuses != nil && !slices.Contains(f.Statuses, row.Status) || f.Parent != nil && *f.Parent != value(row.ParentSessionID) {
		return false
	}
	for _, tag := range f.Tags {
		if !slices.Contains(row.Tags, tag) {
			return false
		}
	}
	return true
}

func statusOrder(status string) int {
	if status == "inactive" {
		return 1
	}
	return 0
}

func sessionEpoch(id string, interaction *string, location *time.Location) (time.Time, bool) {
	if ts, err := time.Parse(time.RFC3339Nano, value(interaction)); err == nil {
		return ts, true
	}
	for _, layout := range []string{"2006-01-02T15:04:05", "2006-01-02 15:04:05"} {
		if ts, err := time.ParseInLocation(layout, value(interaction), location); err == nil {
			return firstLocalOccurrence(ts), true
		}
	}
	const prefix = "20060102-150405"
	if len(id) >= len(prefix) {
		if ts, err := time.ParseInLocation(prefix, id[:len(prefix)], location); err == nil {
			return firstLocalOccurrence(ts), true
		}
	}
	return time.Time{}, false
}

// Legacy naive timestamps use Python's fold=0 when a clock change repeats a
// wall time. Go may select the second occurrence depending on the location.
func firstLocalOccurrence(ts time.Time) time.Time {
	start, _ := ts.ZoneBounds()
	if start.IsZero() {
		return ts
	}
	_, offset := ts.Zone()
	_, previous := start.Add(-time.Nanosecond).Zone()
	if previous > offset {
		earlier := ts.Add(-time.Duration(previous-offset) * time.Second)
		_, earlierOffset := earlier.Zone()
		if earlierOffset == previous {
			return earlier
		}
	}
	return ts
}

func archiveEligible(id string, meta storage.Metadata, cutoff time.Time) bool {
	activity, ok := sessionEpoch("", meta.LastInteraction, time.Local)
	if !ok {
		var createdAt *string
		if meta.Creation != nil {
			createdAt = nonempty(meta.Creation.CreatedAt)
		}
		activity, ok = sessionEpoch(id, createdAt, time.Local)
	}
	return ok && activity.Before(cutoff) && !slices.Contains(meta.Tags, "pin")
}
