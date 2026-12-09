package httpapi

import (
	"io"
	"net/http"
	"strings"
)

func (s *Server) registerDocs() {
	s.router.HandleFunc(http.MethodGet, "/openapi.json", s.openapi)
	s.router.HandleFunc(http.MethodHead, "/openapi.json", s.openapi)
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

func (s *Server) openapi(w http.ResponseWriter, _ *http.Request) {
	type operation struct {
		Responses map[string]map[string]string `json:"responses"`
	}
	paths := make(map[string]map[string]operation)
	for path, methods := range s.router.routes {
		if !strings.HasPrefix(path, "/api/") {
			continue
		}
		paths[path] = make(map[string]operation)
		for _, method := range methods {
			paths[path][strings.ToLower(method.method)] = operation{map[string]map[string]string{
				"200": {"description": "Successful Response"},
			}}
		}
	}
	WriteJSON(w, 200, struct {
		OpenAPI string                          `json:"openapi"`
		Info    map[string]string               `json:"info"`
		Paths   map[string]map[string]operation `json:"paths"`
		Servers []map[string]string             `json:"servers"`
	}{"3.1.0", map[string]string{"title": "Wing Gateway API", "version": "0.1.0"}, paths,
		[]map[string]string{{"url": "http://127.0.0.1:32523", "description": "Local development"}}})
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
