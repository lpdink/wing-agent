package httpapi

import (
	_ "embed"
	"encoding/json"
	"io"
	"net/http"
	"strconv"
	"strings"
)

func (s *Server) registerDocs() {
	s.router.HandleFunc(http.MethodGet, "/openapi.json", s.serveOpenAPI)
	s.router.HandleFunc(http.MethodHead, "/openapi.json", s.serveOpenAPI)
	for _, page := range []struct{ path, html string }{
		{"/docs", swaggerUI}, {"/docs/oauth2-redirect", swaggerOAuth}, {"/redoc", redocUI},
	} {
		handler := func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			_, _ = io.WriteString(w, page.html)
		}
		s.router.HandleFunc(http.MethodGet, page.path, handler)
		s.router.HandleFunc(http.MethodHead, page.path, handler)
	}
}

// Edit the OpenAPI 3.1 source alongside the Go routes and their HTTP cases in
// openapi_test.go. Partial servers expose only the operations they register.
//
//go:embed openapi.json
var gatewayOpenAPI []byte

func (s *Server) buildOpenAPI() []byte {
	var document struct {
		OpenAPI    string                                `json:"openapi"`
		Info       json.RawMessage                       `json:"info"`
		Servers    json.RawMessage                       `json:"servers"`
		Tags       json.RawMessage                       `json:"tags"`
		Paths      map[string]map[string]json.RawMessage `json:"paths"`
		Components json.RawMessage                       `json:"components"`
	}
	if err := json.Unmarshal(gatewayOpenAPI, &document); err != nil {
		panic(err)
	}
	knownPaths := document.Paths
	document.Paths = make(map[string]map[string]json.RawMessage)
	for path, methods := range s.router.routes {
		if !strings.HasPrefix(path, "/api/") {
			continue
		}
		operations := make(map[string]json.RawMessage, len(methods))
		for _, route := range methods {
			method := strings.ToLower(route.method)
			operation := route.openapi
			if operation == nil {
				operation = knownPaths[path][method]
			}
			if operation == nil {
				s.options.Logger.Error("missing OpenAPI operation", "method", route.method, "path", path)
				return nil
			}
			operations[method] = operation
		}
		document.Paths[path] = operations
	}
	return mustEncode(document)
}

func (s *Server) serveOpenAPI(w http.ResponseWriter, r *http.Request) {
	if s.openapi == nil {
		WriteError(w, &Error{Status: http.StatusInternalServerError, Detail: "Incomplete OpenAPI document"})
		return
	}
	w.Header().Set("Content-Type", "application/json")
	if r.Method == http.MethodHead {
		w.Header().Set("Content-Length", strconv.Itoa(len(s.openapi)))
		w.WriteHeader(200)
		return
	}
	_, _ = w.Write(s.openapi)
}

const swaggerUI = `<!doctype html><html lang="en"><head><meta charset="utf-8">
<title>Wing Gateway API - Swagger UI</title>
<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui.css"></head>
<body><div id="swagger-ui"></div>
<script src="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui-bundle.js"></script>
<script>SwaggerUIBundle({url:'/openapi.json',dom_id:'#swagger-ui',deepLinking:true,oauth2RedirectUrl:location.origin+'/docs/oauth2-redirect'});</script>
</body></html>`

const redocUI = `<!doctype html><html lang="en"><head><meta charset="utf-8">
<title>Wing Gateway API - ReDoc</title></head><body><redoc spec-url="/openapi.json"></redoc>
<script src="https://cdn.jsdelivr.net/npm/redoc@next/bundles/redoc.standalone.js"></script>
</body></html>`

const swaggerOAuth = `<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Swagger UI OAuth redirect</title></head>
<body><script src="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/oauth2-redirect.js"></script></body></html>`
