package wake

import (
	"encoding/json"
	"errors"
	"math"
	"regexp"
	"strconv"
	"strings"
	"time"
)

type CreateRequest struct {
	Kind            string  `json:"kind"`
	TargetSessionID *string `json:"target_session_id"`
	SourceSessionID *string `json:"source_session_id"`
	OnEvents        *string `json:"on_events"`
	Spec            *string `json:"spec"`
	Prompt          *string `json:"prompt"`
	Times           *int64  `json:"times"`
	CycleGuard      bool    `json:"cycle_guard"`
}

type Info struct {
	ID              int64   `json:"id"`
	Kind            string  `json:"kind"`
	TargetSessionID string  `json:"target_session_id"`
	SourceSessionID *string `json:"source_session_id"`
	OnEvents        string  `json:"on_events"`
	Spec            *string `json:"spec"`
	Prompt          *string `json:"prompt"`
	State           string  `json:"state"`
	FireCount       int64   `json:"fire_count"`
	LastFireAt      *string `json:"last_fire_at"`
	LastError       *string `json:"last_error"`
	CreatedAt       *string `json:"created_at"`
	NextFireAt      *string `json:"next_fire_at"`
}

type CreateResponse struct {
	Wake    Info `json:"wake"`
	Created bool `json:"created"`
}

type ListResponse struct {
	Wakes []Info `json:"wakes"`
}

type CancelRequest struct {
	ID *int64 `json:"id"`
}

type CancelResponse struct {
	OK       bool `json:"ok"`
	Canceled bool `json:"canceled"`
}

func Project(t Trigger, loc *time.Location) Info {
	local := func(ms *int64) *string {
		if ms == nil {
			return nil
		}
		return new(localISO(time.UnixMilli(*ms).In(loc)))
	}
	return Info{
		ID: t.ID, Kind: t.Kind, TargetSessionID: t.TargetSessionID,
		SourceSessionID: t.SourceSessionID, OnEvents: t.OnEvents, Spec: t.Spec,
		Prompt: t.Prompt, State: t.State, FireCount: t.FireCount,
		LastFireAt: local(t.LastFireAtMS), LastError: t.LastError,
		CreatedAt: local(&t.CreatedAtMS), NextFireAt: local(t.NextFireAtMS),
	}
}

func localISO(t time.Time) string {
	layout := "2006-01-02T15:04:05"
	if t.Nanosecond() != 0 {
		layout += ".000000"
	}
	return t.Format(layout)
}

// ParseAll validates an explicitly provided /api/wake/list all value. The
// transport supplies false for an absent query parameter.
func ParseAll(text string) (bool, error) {
	switch strings.ToLower(text) {
	case "1", "true", "t", "on", "yes", "y":
		return true, nil
	case "0", "false", "f", "off", "no", "n":
		return false, nil
	default:
		return false, errorf(ErrValidation, "all must be a boolean")
	}
}

// Registration validates required wire fields before dispatching to the service.
func (r CreateRequest) Registration() (Registration, error) {
	if r.Kind != Session && r.Kind != Timer {
		return Registration{}, errorf(ErrValidation, "kind must be session or timer")
	}
	if r.TargetSessionID == nil {
		return Registration{}, errorf(ErrValidation, "target_session_id is required")
	}
	return Registration{
		Kind: r.Kind, TargetSessionID: *r.TargetSessionID, SourceSessionID: r.SourceSessionID,
		OnEvents: r.OnEvents, Spec: r.Spec, Prompt: r.Prompt, Times: r.Times, CycleGuard: r.CycleGuard,
	}, nil
}

func (r *CreateRequest) UnmarshalJSON(data []byte) error {
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(data, &fields); err != nil {
		return err
	}
	*r = CreateRequest{}
	var times *wireInteger
	if raw, ok := fields["cycle_guard"]; ok {
		var value string
		if err := json.Unmarshal(raw, &value); err == nil && string(raw) != "null" {
			var parseErr error
			r.CycleGuard, parseErr = ParseAll(value)
			if parseErr != nil {
				return errors.New("cycle_guard must be a boolean")
			}
		} else if value, err := strconv.ParseFloat(string(raw), 64); err == nil && (value == 0 || value == 1) {
			r.CycleGuard = value == 1
		} else if string(raw) == "true" || string(raw) == "false" {
			r.CycleGuard = string(raw) == "true"
		} else {
			return errors.New("cycle_guard must be a boolean")
		}
	}
	for _, field := range []struct {
		name string
		dst  any
	}{
		{"kind", &r.Kind}, {"target_session_id", &r.TargetSessionID}, {"source_session_id", &r.SourceSessionID},
		{"on_events", &r.OnEvents}, {"spec", &r.Spec}, {"prompt", &r.Prompt}, {"times", &times},
	} {
		if raw, ok := fields[field.name]; ok {
			if err := json.Unmarshal(raw, field.dst); err != nil {
				return err
			}
		}
	}
	r.Times = (*int64)(times)
	return nil
}

func (r *CancelRequest) UnmarshalJSON(data []byte) error {
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(data, &fields); err != nil {
		return err
	}
	var id *wireInteger
	if raw, ok := fields["id"]; ok {
		if err := json.Unmarshal(raw, &id); err != nil {
			return err
		}
	}
	r.ID = (*int64)(id)
	return nil
}

// ProjectList retains an empty array when there are no visible triggers.
func ProjectList(rows []Trigger, loc *time.Location) ListResponse {
	response := ListResponse{Wakes: make([]Info, 0, len(rows))}
	for _, t := range rows {
		response.Wakes = append(response.Wakes, Project(t, loc))
	}
	return response
}

var integerText = regexp.MustCompile(`^[+-]?[0-9]+(?:_[0-9]+)*(?:\.0+)?$`)

type wireInteger int64

func (i *wireInteger) UnmarshalJSON(data []byte) error {
	text := string(data)
	invalid := errors.New("expected an integer")
	switch text {
	case "true":
		*i = 1
		return nil
	case "false":
		*i = 0
		return nil
	}
	if strings.HasPrefix(text, `"`) {
		if err := json.Unmarshal(data, &text); err != nil {
			return err
		}
		text = strings.TrimSpace(text)
		if !integerText.MatchString(text) {
			return invalid
		}
		text, _, _ = strings.Cut(strings.ReplaceAll(text, "_", ""), ".")
	}
	if n, err := strconv.ParseInt(text, 10, 64); err == nil {
		*i = wireInteger(n)
		return nil
	}
	if strings.ContainsAny(text, ".eE") {
		n, err := strconv.ParseFloat(text, 64)
		if err == nil && n == math.Trunc(n) && n > -0x1p63 && n < 0x1p63 {
			*i = wireInteger(n)
			return nil
		}
	}
	return invalid
}
