package app

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"regexp"
	"strconv"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/memory"
)

const memoryPath = "/api/memory"

type memoryRouteStore interface {
	Create(context.Context, string, string, *memory.Origin) (memory.Receipt, error)
	Browse(context.Context, memory.Browse) (memory.Page, error)
	Get(context.Context, int64) (memory.Detail, error)
	Update(context.Context, int64, memory.Patch) (memory.Receipt, error)
	Delete(context.Context, int64) error
}

func registerMemoryRoutes(router *httpapi.Router, store memoryRouteStore) {
	routes := memoryRoutes{store}
	router.HandleFunc(http.MethodPost, memoryPath, routes.create)
	router.HandleFunc(http.MethodPost, memoryPath+"/list", routes.browse(false))
	router.HandleFunc(http.MethodPost, memoryPath+"/search", routes.browse(true))
	router.HandleFunc(http.MethodGet, memoryPath+"/{id}", routes.get)
	router.HandleFunc(http.MethodPatch, memoryPath+"/{id}", routes.update)
	router.HandleFunc(http.MethodDelete, memoryPath+"/{id}", routes.delete)
}

type memoryRoutes struct{ store memoryRouteStore }

func memoryError(w http.ResponseWriter, err error) {
	var problem *memory.Error
	var input *memory.InputError
	switch {
	case errors.As(err, &problem):
		httpapi.WriteError(w, &httpapi.Error{Status: problem.Status, Code: problem.Code, Detail: problem.Detail})
	case errors.As(err, &input):
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: input.Error()})
	default:
		httpapi.WriteError(w, err)
	}
}

func decodeMemory(w http.ResponseWriter, r *http.Request, into any, required ...string) error {
	var raw json.RawMessage
	if err := httpapi.DecodeJSON(w, r, &raw); err != nil {
		return err
	}
	return memory.DecodeInput(raw, into, required...)
}

type memoryCreateBody struct {
	Summary string          `json:"summary"`
	Content string          `json:"content"`
	Origin  json.RawMessage `json:"origin"`
}

func (m memoryRoutes) create(w http.ResponseWriter, r *http.Request) {
	var body memoryCreateBody
	if err := decodeMemory(w, r, &body, "summary", "content"); err != nil {
		memoryError(w, err)
		return
	}
	var origin *memory.Origin
	if body.Origin != nil {
		origin = &memory.Origin{}
		if err := memory.DecodeInput(body.Origin, origin, "session_id", "model_name"); err != nil {
			memoryError(w, err)
			return
		}
	}
	value, err := m.store.Create(r.Context(), body.Summary, body.Content, origin)
	if err != nil {
		memoryError(w, err)
		return
	}
	httpapi.WriteJSON(w, 201, value)
}

func (m memoryRoutes) browse(search bool) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		var body memory.Browse
		var required []string
		if search {
			required = []string{"text"}
		}
		if err := decodeMemory(w, r, &body, required...); err != nil {
			memoryError(w, err)
			return
		}
		if !search && body.Text != nil {
			memoryError(w, &memory.InputError{Field: "text", Detail: "Extra inputs are not permitted"})
			return
		}
		value, err := m.store.Browse(r.Context(), body)
		if err != nil {
			memoryError(w, err)
			return
		}
		httpapi.WriteJSON(w, 200, value)
	}
}

var decimalID = regexp.MustCompile(`^-?[0-9]+$`)

func memoryID(r *http.Request) (int64, error) {
	text := r.PathValue("id")
	if text == "" {
		text = strings.TrimPrefix(r.URL.Path, memoryPath+"/")
	}
	if !decimalID.MatchString(text) {
		return 0, &memory.InputError{Field: "id", Detail: "Use a decimal integer memory ID"}
	}
	id, err := strconv.ParseInt(text, 10, 64)
	if err != nil {
		return 0, &memory.Error{Status: 400, Detail: "id must be a positive integer up to 9223372036854775807."}
	}
	return id, nil
}

func (m memoryRoutes) get(w http.ResponseWriter, r *http.Request) {
	id, err := memoryID(r)
	if err != nil {
		memoryError(w, err)
		return
	}
	value, err := m.store.Get(r.Context(), id)
	if err != nil {
		memoryError(w, err)
		return
	}
	httpapi.WriteJSON(w, 200, value)
}

func (m memoryRoutes) update(w http.ResponseWriter, r *http.Request) {
	id, err := memoryID(r)
	if err != nil {
		memoryError(w, err)
		return
	}
	var body memory.Patch
	if err := decodeMemory(w, r, &body); err != nil {
		memoryError(w, err)
		return
	}
	value, err := m.store.Update(r.Context(), id, body)
	if err != nil {
		memoryError(w, err)
		return
	}
	httpapi.WriteJSON(w, 200, value)
}

func (m memoryRoutes) delete(w http.ResponseWriter, r *http.Request) {
	id, err := memoryID(r)
	if err != nil {
		memoryError(w, err)
		return
	}
	if err := m.store.Delete(r.Context(), id); err != nil {
		memoryError(w, err)
		return
	}
	httpapi.WriteJSON(w, 200, struct {
		ID int64 `json:"id"`
	}{id})
}
