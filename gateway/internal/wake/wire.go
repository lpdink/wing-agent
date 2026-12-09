package wake

import "time"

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
