package app

import (
	"context"
	"net/http"
	"regexp"
	"strconv"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/cacheledger"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

func cacheObserver(ledger *cacheledger.Ledger) func(context.Context, turn.CacheCall) turn.CacheAttribution {
	return func(ctx context.Context, call turn.CacheCall) turn.CacheAttribution {
		prompt, err := call.Usage.PromptTokenCount().Int64()
		if err != nil {
			return turn.CacheAttribution{}
		}
		cached, err := call.Usage.CachedTokenCount().Int64()
		if err != nil {
			return turn.CacheAttribution{}
		}
		attribution := ledger.Record(ctx, cacheledger.Call{
			SessionID: call.SessionID, Purpose: call.Purpose, Model: call.Model, Provider: call.Provider,
			Prompt: prompt, Cached: cached, Segments: call.Segments,
		})
		return turn.CacheAttribution(attribution)
	}
}

func registerCacheRoutes(router *httpapi.Router, ledger *cacheledger.Ledger, resolve func(context.Context, string) (string, error)) {
	router.RegisterApplication(httpapi.ApplicationRoutes{SessionCache: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		query := r.URL.Query()
		var requested string
		var problems []string
		if ids := query["session_id"]; len(ids) == 0 {
			problems = append(problems, "Field required")
		} else {
			requested = ids[len(ids)-1]
		}
		limit := cacheledger.DefaultLimit
		if limits := query["limit"]; len(limits) != 0 {
			var problem string
			limit, problem = cacheLimit(limits[len(limits)-1])
			if problem != "" {
				problems = append(problems, problem)
			}
		}
		if len(problems) != 0 {
			httpapi.WriteError(w, &httpapi.Error{Status: http.StatusUnprocessableEntity, Detail: strings.Join(problems, "; ")})
			return
		}
		canonical, err := resolve(r.Context(), requested)
		if err != nil {
			canonical = ""
		}
		httpapi.WriteJSON(w, http.StatusOK, ledger.Report(r.Context(), canonical, requested, limit))
	})})
}

// Match the query integer coercion used by FastAPI, including string numbers
// with a zero fractional part or digit separators.
var cacheLimitSyntax = regexp.MustCompile(`^[+-]?[0-9]+(_[0-9]+)*(\.0+)?$`)

func cacheLimit(raw string) (int, string) {
	raw = strings.TrimSpace(raw)
	if !cacheLimitSyntax.MatchString(raw) {
		return 0, "Input should be a valid integer, unable to parse string as an integer"
	}
	integer, _, _ := strings.Cut(raw, ".")
	limit, _ := strconv.ParseInt(strings.ReplaceAll(integer, "_", ""), 10, 64)
	if limit < 1 {
		return 0, "Input should be greater than or equal to 1"
	}
	if limit > cacheledger.MaxCalls {
		return 0, "Input should be less than or equal to 200"
	}
	return int(limit), ""
}
