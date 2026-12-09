package app

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"slices"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func (s *sessionTransport) list(w http.ResponseWriter, r *http.Request) {
	filter, err := parseListFilter(r)
	if err != nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 400, Detail: err.Error()})
		return
	}
	rows, err := s.service.List(r.Context(), filter)
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	type item struct {
		httpapi.SessionListRow
		SortTime *float64 `json:"sort_time,omitempty"`
	}
	entries := make([]item, 0, len(rows))
	for _, row := range rows {
		entries = append(entries, item{SessionListRow: watchRow(row)})
	}
	httpapi.WriteJSON(w, 200, struct {
		Sessions []item `json:"sessions"`
	}{entries})
}

func parseListFilter(r *http.Request) (session.ListFilter, error) {
	query := r.URL.Query()
	for _, key := range []string{"status", "tag", "parent"} {
		if len(query[key]) > 1 {
			return session.ListFilter{}, fmt.Errorf("%s filter must be given once", key)
		}
	}
	var filter session.ListFilter
	if query.Has("status") {
		available := []string{"idle", "inactive", "waiting", "working"}
		unknown := []string{}
		for value := range strings.SplitSeq(query.Get("status"), ",") {
			value = strings.TrimSpace(value)
			if value == "" {
				return filter, fmt.Errorf("status filter must not contain empty values")
			}
			if !slices.Contains(available, value) && !slices.Contains(unknown, value) {
				unknown = append(unknown, value)
			}
			filter.Statuses = append(filter.Statuses, value)
		}
		if len(unknown) != 0 {
			slices.Sort(unknown)
			return filter, fmt.Errorf("unknown status filter value(s): %s; available: %s", strings.Join(unknown, ", "), strings.Join(available, ", "))
		}
	}
	if query.Has("tag") {
		for tag := range strings.SplitSeq(query.Get("tag"), ",") {
			filter.Tags = append(filter.Tags, strings.TrimSpace(tag))
		}
	}
	if query.Has("parent") {
		parent := query.Get("parent")
		if err := httpapi.ValidateSessionID(parent, "parent filter"); err != nil {
			return filter, err
		}
		filter.Parent = &parent
	}
	return filter, nil
}

func (s *sessionTransport) ListRows(ctx context.Context) ([]httpapi.SessionListRow, error) {
	rows, err := s.service.List(ctx, session.ListFilter{})
	if err != nil {
		return nil, err
	}
	out := make([]httpapi.SessionListRow, 0, len(rows))
	for _, row := range rows {
		out = append(out, watchRow(row))
	}
	return out, nil
}

func (s *sessionTransport) ListRow(ctx context.Context, id string) (*httpapi.SessionListRow, error) {
	row, err := s.service.ReadListRow(ctx, id)
	if row == nil || err != nil {
		return nil, err
	}
	result := watchRow(*row)
	return &result, nil
}

func watchRow(row session.Row) httpapi.SessionListRow {
	tags := make(map[string]httpapi.TagMeta, len(row.TagMeta))
	for tag, value := range row.TagMeta {
		tags[tag] = httpapi.TagMeta{AddedAt: value.AddedAt}
	}
	return httpapi.SessionListRow{ID: row.ID, Name: row.Name, Workspace: row.Workspace,
		ParentSessionID: row.ParentSessionID, LastInteraction: row.LastInteraction,
		LastTurnEnd: row.LastTurnEnd, LastTurnSubtype: row.LastTurnSubtype, Status: row.Status,
		Tags: row.Tags, TagMeta: tags, ModelID: row.ModelID, ModelName: &row.ModelName,
		ProviderName: &row.ProviderName, ModelDisplayName: row.DisplayName,
		SortTime: row.SortTime,
	}
}

func nonemptyString(value string) *string {
	if value == "" {
		return nil
	}
	return &value
}

func (s *sessionTransport) update(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID *string `json:"session_id"`
		session.UpdateOptions
	}
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	if body.ID == nil {
		httpapi.WriteError(w, requiredSessionField("session_id"))
		return
	}
	if _, err := s.service.Update(r.Context(), *body.ID, body.UpdateOptions); err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, 200, httpapi.OK{OK: true})
}

func (s *sessionTransport) release(w http.ResponseWriter, r *http.Request) {
	body, err := decodeSessionBody(w, r)
	if err != nil {
		httpapi.WriteError(w, err)
		return
	}
	result, err := s.service.Release(r.Context(), *body.ID)
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, 200, struct {
		httpapi.OK
		session.ReleaseResult
	}{httpapi.OK{OK: true}, result})
}

func (s *sessionTransport) tag(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID     *string  `json:"session_id"`
		Add    []string `json:"add"`
		Remove []string `json:"remove"`
	}
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	if body.ID == nil {
		httpapi.WriteError(w, requiredSessionField("session_id"))
		return
	}
	result, err := s.service.Tags(r.Context(), *body.ID, body.Add, body.Remove)
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, 200, struct {
		httpapi.OK
		ID string `json:"session_id"`
		session.TagResult
	}{httpapi.OK{OK: true}, *body.ID, result})
}

func (s *sessionTransport) fork(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Source *string `json:"source_session_id"`
		Target *string `json:"target_uuid"`
	}
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	if body.Source == nil || body.Target == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: "source_session_id and target_uuid are required"})
		return
	}
	fork, err := s.service.Fork(r.Context(), *body.Source, *body.Target)
	if errors.Is(err, session.ErrNotFound) {
		httpapi.WriteError(w, &httpapi.Error{Status: 404, Detail: "session or uuid not found"})
		return
	}
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, 200, struct {
		ID    string `json:"session_id"`
		Draft string `json:"draft"`
	}{fork.Session.ID, fork.Draft})
}

func (s *sessionTransport) branches(w http.ResponseWriter, r *http.Request) {
	if !r.URL.Query().Has("session_id") {
		httpapi.WriteError(w, requiredSessionField("session_id"))
		return
	}
	targets, err := s.service.Branches(r.Context(), r.URL.Query().Get("session_id"))
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	type branchTarget struct {
		conversation.BranchTarget
		Role conversation.Role `json:"role"`
	}
	out := make([]branchTarget, 0, len(targets))
	for _, target := range targets {
		out = append(out, branchTarget{target, conversation.RoleUser})
	}
	httpapi.WriteJSON(w, 200, struct {
		Targets []branchTarget `json:"targets"`
	}{out})
}

func (s *sessionTransport) rewind(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID     *string `json:"session_id"`
		Target *string `json:"target_uuid"`
	}
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	if body.ID == nil || body.Target == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: "session_id and target_uuid are required"})
		return
	}
	draft, err := s.service.Rewind(r.Context(), *body.ID, *body.Target)
	if errors.Is(err, session.ErrInvalidInput) && strings.HasSuffix(err.Error(), " is not a message in history") {
		httpapi.WriteError(w, &httpapi.Error{Status: 400, Detail: fmt.Sprintf("UUID %q not found in history", *body.Target)})
		return
	}
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, 200, struct {
		httpapi.OK
		Draft *string `json:"draft"`
	}{httpapi.OK{OK: true}, draft})
}

func (s *sessionTransport) archive(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID       *string `json:"session_id"`
		Archived *bool   `json:"archived"`
	}
	// A missing field keeps the default. An explicit null clears the pointer.
	body.Archived = new(true)
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	if body.ID == nil {
		httpapi.WriteError(w, requiredSessionField("session_id"))
		return
	}
	if body.Archived == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: "Input should be a valid boolean"})
		return
	}
	result, err := s.service.Archive(r.Context(), *body.ID, *body.Archived)
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, 200, struct {
		httpapi.OK
		ID string `json:"session_id"`
		session.ArchiveResult
	}{httpapi.OK{OK: true}, *body.ID, result})
}

func (s *sessionTransport) listArchived(w http.ResponseWriter, r *http.Request) {
	rows, err := s.service.ListArchived(r.Context())
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	config := s.config()
	type archivedRow struct {
		ID              string   `json:"id"`
		Name            *string  `json:"name"`
		Workspace       *string  `json:"workspace"`
		TemplateName    *string  `json:"template_name"`
		LastInteraction *string  `json:"last_interaction"`
		ArchivedAt      *string  `json:"archived_at"`
		Tags            []string `json:"tags"`
		ModelID         *string  `json:"model_id"`
		ModelName       *string  `json:"model_name"`
		ProviderName    *string  `json:"provider_name"`
		DisplayName     *string  `json:"model_display_name"`
	}
	result := make([]archivedRow, 0, len(rows))
	for _, row := range rows {
		var displayName *string
		if row.ModelID != nil {
			if ref, found := config.LookupModel(*row.ModelID); found {
				displayName = ref.Spec.DisplayName
			}
		}
		result = append(result, archivedRow{
			ID: row.ID, Name: row.Name, Workspace: row.Workspace, TemplateName: row.TemplateName,
			LastInteraction: row.LastInteraction, ArchivedAt: row.ArchivedAt, Tags: append([]string{}, row.Tags...),
			ModelID: row.ModelID, ModelName: row.ModelName, ProviderName: row.ProviderName, DisplayName: displayName,
		})
	}
	httpapi.WriteJSON(w, 200, struct {
		Sessions []archivedRow `json:"sessions"`
	}{result})
}

type sessionBody struct {
	ID *string `json:"session_id"`
}

func decodeSessionBody(w http.ResponseWriter, r *http.Request) (sessionBody, error) {
	var body sessionBody
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		return body, err
	}
	if body.ID == nil {
		return body, requiredSessionField("session_id")
	}
	return body, nil
}

func requiredSessionField(name string) *httpapi.Error {
	return &httpapi.Error{Status: 422, Detail: "Field required: " + name}
}

func (s *sessionTransport) compact(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID          *string `json:"session_id"`
		Instruction string  `json:"instruction"`
	}
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	if body.ID == nil {
		httpapi.WriteError(w, requiredSessionField("session_id"))
		return
	}
	ctx, cancel := context.WithTimeout(r.Context(), 20*time.Minute)
	defer cancel()
	result, err := s.service.Compact(ctx, *body.ID, body.Instruction)
	if errors.Is(err, context.Canceled) {
		httpapi.WriteError(w, &httpapi.Error{Status: 409, Code: "conflict", Detail: "compaction interrupted"})
		return
	}
	if errors.Is(err, context.DeadlineExceeded) {
		httpapi.WriteError(w, &httpapi.Error{Status: 504, Detail: "compact timed out (1200s)"})
		return
	}
	if err != nil {
		response := sessionError(err)
		var coded *httpapi.Error
		if !errors.As(response, &coded) {
			response = &httpapi.Error{Status: 500, Detail: "compact failed: " + err.Error()}
		}
		httpapi.WriteError(w, response)
		return
	}
	httpapi.WriteJSON(w, 200, struct {
		httpapi.OK
		session.CompactResult
	}{httpapi.OK{OK: true}, result})
}
