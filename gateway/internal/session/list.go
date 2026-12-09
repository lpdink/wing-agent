package session

import (
	"cmp"
	"context"
	"errors"
	"io/fs"
	"slices"
	"strings"
	"syscall"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type ListFilter struct {
	Statuses []string
	Tags     []string
	Parent   *string
}

type Row struct {
	ID              string                     `json:"id"`
	Name            *string                    `json:"name"`
	Workspace       *string                    `json:"workspace"`
	ParentSessionID *string                    `json:"parent_session_id"`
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

type listingBackend interface {
	ReadSummary(string) (*storage.Summary, error)
	ReadSummariesForIDs([]string) ([]storage.Summary, error)
}

func (s *Service) List(ctx context.Context, filter ListFilter) ([]Row, error) {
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
		var ids []string
		if activeOnly {
			for id, owner := range owners {
				if owner.managed.store == backend {
					ids = append(ids, id)
				}
			}
			if len(ids) == 0 {
				continue
			}
		}
		var summaries []storage.Summary
		if reader, ok := backend.(listingBackend); activeOnly && ok {
			summaries, err = reader.ReadSummariesForIDs(ids)
		} else {
			summaries, err = backend.ListSummaries()
		}
		if err != nil {
			if listPathUnavailable(backend, err) {
				continue
			}
			return nil, err
		}
		for _, summary := range summaries {
			owner := owners[summary.ID]
			if seen[summary.ID] || (owner != nil && owner.managed.store != backend) {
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
	return rows, nil
}

func (s *Service) ownersByID() map[string]*Session {
	owners := make(map[string]*Session)
	for _, owner := range s.owners() {
		owners[owner.id] = owner
	}
	return owners
}

// ReadListRow projects the exact key reported by a list change notification.
// An owner shadows the same key in other backends, even when its row is hidden.
func (s *Service) ReadListRow(ctx context.Context, id string) (*Row, error) {
	if storage.ValidateSessionID(id) != nil {
		return nil, nil
	}
	s.mu.Lock()
	owner := s.loaded[id]
	s.mu.Unlock()
	backends := []Backend{s.options.File, s.memory}
	if owner != nil {
		backends = []Backend{owner.managed.store}
	}
	for _, backend := range backends {
		// FileStore opens paths using filesystem identity. Require the exact
		// directory entry so a notification for an alias cannot recreate a row.
		if backend.Durable() {
			key, err := backend.ResolveID(id)
			if listPathUnavailable(backend, err) {
				continue
			}
			if err != nil {
				return nil, err
			}
			if key != id {
				continue
			}
		}
		reader, ok := backend.(listingBackend)
		if !ok {
			return nil, ErrUnsupported
		}
		summary, err := reader.ReadSummary(id)
		if listPathUnavailable(backend, err) {
			continue
		}
		if err != nil {
			return nil, err
		}
		if summary != nil {
			cfg, err := s.config()
			if err != nil {
				return nil, err
			}
			return listRow(ctx, cfg, *summary, owner)
		}
	}
	return nil, nil
}

func listPathUnavailable(backend Backend, err error) bool {
	return backend.Durable() && (errors.Is(err, fs.ErrNotExist) || errors.Is(err, fs.ErrPermission) ||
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
	return &Row{
		ID: summary.ID, Name: name, Workspace: meta.Workspace, ParentSessionID: meta.ParentSessionID,
		LastInteraction: meta.LastInteraction, LastTurnEnd: meta.LastTurnEnd, LastTurnSubtype: meta.LastTurnSubtype,
		Status: status, Tags: tags, TagMeta: cleanTagMeta(meta.TagMeta, tags), ModelID: nonempty(model.ID),
		ModelName: model.Name, ProviderName: model.ProviderName,
		DisplayName: ModelDisplayName(config, model.ProviderName, model.Name),
		SortTime:    sessionSortTime(summary.ID, meta.LastInteraction),
	}, nil
}

// ModelDisplayName resolves the current display declaration for a bound call name.
func ModelDisplayName(config *settings.Config, providerName, modelName string) *string {
	provider, _ := config.LookupProvider(providerName)
	spec, _ := provider.LookupModel(modelName)
	if strings.TrimSpace(value(spec.DisplayName)) == "" {
		return nil
	}
	return spec.DisplayName
}

func sessionSortTime(id string, interaction *string) float64 {
	epoch := sessionEpoch(id, interaction)
	if epoch.IsZero() {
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

func sessionEpoch(id string, interaction *string) time.Time {
	for _, layout := range []string{time.RFC3339Nano, "2006-01-02T15:04:05", "2006-01-02 15:04:05"} {
		if ts, err := time.ParseInLocation(layout, value(interaction), time.Local); err == nil {
			return ts
		}
	}
	const prefix = "20060102-150405"
	if len(id) >= len(prefix) {
		if ts, err := time.ParseInLocation(prefix, id[:len(prefix)], time.Local); err == nil {
			return ts
		}
	}
	return time.Time{}
}

func archiveEligible(id string, meta storage.Metadata, cutoff time.Time) bool {
	activity := sessionEpoch(id, meta.LastInteraction)
	return !activity.IsZero() && activity.Before(cutoff) && !slices.Contains(meta.Tags, "pin")
}
