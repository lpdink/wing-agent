package app

import (
	"context"
	"net/http"
	"strconv"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/cacheledger"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

func cacheObserver(ledger *cacheledger.Ledger) func(context.Context, turn.CacheCall) turn.CacheAttribution {
	return func(ctx context.Context, call turn.CacheCall) turn.CacheAttribution {
		attribution := ledger.Record(ctx, cacheledger.Call{
			SessionID: call.SessionID, Purpose: call.Purpose, Model: call.Model, Provider: call.Provider,
			Prompt: call.Usage.PromptTokens, Cached: call.Usage.CachedTokens, Segments: call.Segments,
		})
		return turn.CacheAttribution(attribution)
	}
}

func registerCacheRoutes(router *httpapi.Router, ledger *cacheledger.Ledger, resolve func(context.Context, string) (string, error)) {
	router.RegisterApplication(httpapi.ApplicationRoutes{SessionCache: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		query := r.URL.Query()
		ids := query["session_id"]
		if len(ids) == 0 {
			httpapi.WriteError(w, &httpapi.Error{Status: http.StatusUnprocessableEntity, Detail: "Field required: session_id"})
			return
		}
		limit := cacheledger.DefaultLimit
		if limits := query["limit"]; len(limits) != 0 {
			var err error
			limit, err = strconv.Atoi(strings.TrimSpace(limits[len(limits)-1]))
			if err != nil || limit < 1 || limit > cacheledger.MaxCalls {
				httpapi.WriteError(w, &httpapi.Error{Status: http.StatusUnprocessableEntity, Detail: "limit must be an integer between 1 and 200"})
				return
			}
		}
		requested := ids[len(ids)-1]
		canonical, err := resolve(r.Context(), requested)
		if err != nil {
			canonical = ""
		}
		httpapi.WriteJSON(w, http.StatusOK, ledger.Report(r.Context(), canonical, requested, limit))
	})})
}
