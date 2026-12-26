package httpapi

import (
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/fleet"
)

func TestFleetProxyAuthorityAndRawTarget(t *testing.T) {
	for _, tc := range []struct {
		path, want string
	}{
		{"/m/d%65v/api/a%2fb/../%E9%9B%AA?value=%2f&value=+", "http://127.0.0.1:43123/api/a%2fb/../%E9%9B%AA?value=%2f&value=+"},
		{"/m/dev//arbitrary.test/p?flag", "http://127.0.0.1:43123//arbitrary.test/p?flag"},
		{"/m/dev%2Fapi/models", ""},
	} {
		r := httptest.NewRequest(http.MethodGet, tc.path, nil)
		alias, suffix, matched := fleetPath(r.URL.Path)
		if !matched {
			t.Fatalf("Fleet path not recognized: %s", tc.path)
		}
		w := httptest.NewRecorder()
		remote := fleetURL(w, r, alias, suffix, &fleet.Connection{Address: "127.0.0.1:43123"}, "http")
		if tc.want == "" {
			if remote != nil || w.Code != 500 {
				t.Errorf("embedded slash in alias was accepted: %v, status %d", remote, w.Code)
			}
		} else if remote == nil || remote.String() != tc.want {
			t.Errorf("%s mapped to %v, want %s", tc.path, remote, tc.want)
		}
	}
}

func TestFleetHeaderAndRedirectParity(t *testing.T) {
	original := http.Header{
		"Connection": {"x-hop, Accept-Encoding", "close"},
		"X-Hop":      {"discard"}, "Accept-Encoding": {"gzip"},
		"Authorization": {"Bearer hub"}, "X-Api-Key": {"hub"},
		"Range": {"bytes=0-20"}, "Set-Cookie": {"a=1", "b=2"},
	}
	want := http.Header{"Authorization": {"Bearer remote"}, "Range": {"bytes=0-20"},
		"Set-Cookie": {"a=1", "b=2"}, "User-Agent": {""}}
	if got := fleetUpstreamHeaders(original, "remote"); !reflect.DeepEqual(got, want) {
		t.Errorf("headers = %v, want %v", got, want)
	}
	for value, want := range map[string]string{
		"/api/models?x=%2f":                   "/m/dev/api/models?x=%2f",
		"HTTP://127.0.0.1:43123?x=%2F#detail": "/m/dev/?x=%2F#detail",
		"http://127.0.0.1:43123/api/models":   "/m/dev/api/models",
		"http://127.0.0.1:43124/api/models":   "http://127.0.0.1:43124/api/models",
		"https://127.0.0.1:43123/api/models":  "https://127.0.0.1:43123/api/models",
		"//outside.test/api/models":           "//outside.test/api/models",
		"../models":                           "../models",
	} {
		if got := fleetLocation(value, "dev", "127.0.0.1:43123"); got != want {
			t.Errorf("fleetLocation(%q) = %q, want %q", value, got, want)
		}
	}
	for path, want := range map[string]bool{
		"/m/dev/api/workspace/read": true,
		"/m/dev/api/session/media":  true,
		"/m//api/session/media":     false,
		"/m/dev/api/health":         false,
		"/m/dev/api/tools/register": false,
	} {
		if got := FleetQueryKeyAllowed(path); got != want {
			t.Errorf("FleetQueryKeyAllowed(%q) = %t, want %t", path, got, want)
		}
	}
}
