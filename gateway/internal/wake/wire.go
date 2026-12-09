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

func project(t trigger, loc *time.Location) Info {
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

func (r *CreateRequest) UnmarshalJSON(data []byte) error {
	type fields CreateRequest
	body := struct {
		*fields
		Times *wireInteger `json:"times"`
	}{fields: (*fields)(r)}
	if err := json.Unmarshal(data, &body); err != nil {
		return err
	}
	r.Times = (*int64)(body.Times)
	return nil
}

func (r *CancelRequest) UnmarshalJSON(data []byte) error {
	var body struct {
		ID *wireInteger `json:"id"`
	}
	if err := json.Unmarshal(data, &body); err != nil {
		return err
	}
	r.ID = (*int64)(body.ID)
	return nil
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
		if err == nil && n == math.Trunc(n) && n >= -0x1p63 && n < 0x1p63 {
			*i = wireInteger(n)
			return nil
		}
	}
	return invalid
}
