package httpapi

import "net/http"

// ApplicationRoutes injects the handlers owned by the application, session,
// configuration and wake services at their public methods and paths. A nil
// handler leaves that endpoint unregistered.
type ApplicationRoutes struct {
	CreateSession, ResumeSession, ForkSession, UpdateSession   http.Handler
	TagSession, CompactSession, InterruptSession, AsideSession http.Handler
	ReleaseSession, RewindSession, ArchiveSession              http.Handler
	ListSessions, GetSession, SessionInfo, SessionBranches     http.Handler
	SessionCache, ListArchivedSessions                         http.Handler

	Commands, Models, Agents, Tools, Reload http.Handler
	SettingsSchema, SettingsGet             http.Handler
	SettingsStatus, SettingsSet             http.Handler
	WakeCreate, WakeList, WakeCancel, Usage http.Handler
}

func (r *Router) RegisterApplication(a ApplicationRoutes) {
	for _, endpoint := range []struct {
		method  string
		path    string
		handler http.Handler
	}{
		{"POST", "/api/session/create", a.CreateSession},
		{"POST", "/api/session/resume", a.ResumeSession},
		{"POST", "/api/session/fork", a.ForkSession},
		{"POST", "/api/session/update", a.UpdateSession},
		{"POST", "/api/session/tag", a.TagSession},
		{"POST", "/api/session/compact", a.CompactSession},
		{"POST", "/api/session/aside", a.AsideSession},
		{"POST", "/api/session/interrupt", a.InterruptSession},
		{"POST", "/api/session/release", a.ReleaseSession},
		{"POST", "/api/session/rewind", a.RewindSession},
		{"POST", "/api/session/archive", a.ArchiveSession},
		{"GET", "/api/session/list", a.ListSessions},
		{"GET", "/api/session/get", a.GetSession},
		{"GET", "/api/session/info", a.SessionInfo},
		{"GET", "/api/session/branches", a.SessionBranches},
		{"GET", "/api/session/cache", a.SessionCache},
		{"GET", "/api/session/archive", a.ListArchivedSessions},
		{"GET", "/api/commands", a.Commands},
		{"GET", "/api/models", a.Models},
		{"GET", "/api/agents", a.Agents},
		{"GET", "/api/tools", a.Tools},
		{"POST", "/api/system/reload", a.Reload},
		{"GET", "/api/settings/schema", a.SettingsSchema},
		{"GET", "/api/settings/get", a.SettingsGet},
		{"GET", "/api/settings/status", a.SettingsStatus},
		{"POST", "/api/settings/set", a.SettingsSet},
		{"POST", "/api/wake/create", a.WakeCreate},
		{"GET", "/api/wake/list", a.WakeList},
		{"POST", "/api/wake/cancel", a.WakeCancel},
		{"GET", "/api/usage", a.Usage},
	} {
		if endpoint.handler != nil {
			r.Handle(endpoint.method, endpoint.path, endpoint.handler)
		}
	}
}
