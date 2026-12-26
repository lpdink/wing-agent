package httpapi

import (
	"cmp"
	"crypto/md5"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/url"
	"slices"
	"strconv"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/workspace"
)

func (s *Server) registerWorkspace() {
	s.router.HandleFunc(http.MethodGet, "/api/workspace/roots", func(w http.ResponseWriter, _ *http.Request) {
		WriteJSON(w, 200, struct {
			Roots []workspace.Root `json:"roots"`
		}{workspace.Roots()})
	})
	s.router.HandleFunc(http.MethodGet, "/api/workspace/list", workspaceList)
	s.router.HandleFunc(http.MethodGet, "/api/workspace/stat", workspacePath(func(w http.ResponseWriter, _ *http.Request, path string) {
		entry, err := workspace.Stat(path)
		if err != nil {
			writeWorkspaceError(w, err)
			return
		}
		WriteJSON(w, 200, entry)
	}))
	s.router.HandleFunc(http.MethodGet, "/api/workspace/read", workspacePath(workspaceRead))
	s.router.HandleFunc(http.MethodHead, "/api/workspace/read", workspacePath(workspaceRead))
}

func workspacePath(handler func(http.ResponseWriter, *http.Request, string)) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		paths := ParseQuery(r.URL.RawQuery)["path"]
		if len(paths) == 0 {
			WriteError(w, &Error{Status: 422, Detail: fieldRequired})
			return
		}
		handler(w, r, paths[len(paths)-1])
	}
}

func workspaceList(w http.ResponseWriter, r *http.Request) {
	query := ParseQuery(r.URL.RawQuery)
	var issues validationIssues
	var path string
	if paths := query["path"]; len(paths) == 0 {
		issues = append(issues, fieldRequired)
	} else {
		path = paths[len(paths)-1]
	}
	offset, limit := 0, workspace.DefaultListLimit
	for _, param := range []struct {
		name     string
		min, max int
		value    *int
	}{
		{"offset", 0, math.MaxInt, &offset},
		{"limit", 1, workspace.MaxListLimit, &limit},
	} {
		if values := query[param.name]; len(values) != 0 {
			n, detail := QueryInt(values[len(values)-1], param.min, param.max)
			if detail != "" {
				issues = append(issues, detail)
			} else {
				*param.value = n
			}
		}
	}
	if err := issues.err(); err != nil {
		WriteError(w, err)
		return
	}
	listing, err := workspace.List(r.Context(), path, offset, limit)
	if err != nil {
		writeWorkspaceError(w, err)
		return
	}
	WriteJSON(w, 200, listing)
}

func writeWorkspaceError(w http.ResponseWriter, err error) {
	var fileErr *workspace.Error
	if errors.As(err, &fileErr) {
		status := http.StatusBadRequest
		switch fileErr.Kind {
		case workspace.MissingEntry:
			status = http.StatusNotFound
		case workspace.PermissionDenied:
			status = http.StatusForbidden
		case workspace.InvalidPagination:
			status = http.StatusUnprocessableEntity
		}
		err = &Error{Status: status, Detail: fileErr.Detail}
	}
	WriteError(w, err)
}

func workspaceRead(w http.ResponseWriter, r *http.Request, path string) {
	file, err := workspace.OpenRead(path)
	if err != nil {
		writeWorkspaceError(w, err)
		return
	}
	defer file.Close()
	size, modTime := file.Info.Size(), file.Info.ModTime()
	mtime := float64(modTime.Unix()) + float64(modTime.Nanosecond())/1e9
	stamp := strconv.FormatFloat(mtime, 'f', -1, 64)
	if !strings.Contains(stamp, ".") {
		stamp += ".0"
	}
	etag := fmt.Sprintf(`"%x"`, md5.Sum([]byte(stamp+"-"+strconv.FormatInt(size, 10))))
	modified := modTime.UTC().Format(http.TimeFormat)
	rangeValue := r.Header.Get("Range")
	if ifRange := r.Header.Get("If-Range"); ifRange != "" && ifRange != etag && ifRange != modified {
		rangeValue = ""
	}
	var ranges []byteRange
	if rangeValue != "" {
		var detail string
		var status int
		ranges, status, detail = parseByteRanges(rangeValue, size)
		if status != 0 {
			if status == http.StatusRequestedRangeNotSatisfiable {
				w.Header().Set("Content-Range", fmt.Sprintf("bytes */%d", size))
			}
			w.Header().Set("Content-Type", "text/plain; charset=utf-8")
			w.Header().Set("Content-Length", strconv.Itoa(len(detail)))
			w.WriteHeader(status)
			_, _ = io.WriteString(w, detail)
			return
		}
	}
	contentType := file.MIME
	switch contentType {
	case "text/html", "application/xhtml+xml", "image/svg+xml", "application/xml", "text/xml":
		w.Header().Set("Content-Security-Policy", "sandbox")
	}
	if strings.HasPrefix(contentType, "text/") {
		contentType += "; charset=utf-8"
	} else if contentType == "" {
		contentType = "application/octet-stream"
	}
	disposition := `inline; filename="` + file.Name + `"`
	if escaped := strings.ReplaceAll(url.QueryEscape(file.Name), "+", "%20"); escaped != file.Name {
		disposition = "inline; filename*=utf-8''" + escaped
	}
	headers := w.Header()
	headers.Set("Content-Type", contentType)
	headers.Set("Content-Disposition", disposition)
	headers.Set("X-Content-Type-Options", "nosniff")
	headers.Set("ETag", etag)
	headers.Set("Last-Modified", modified)

	// ServeContent handles streaming and multipart encoding. The workspace wire
	// contract has its own Range parser and recognizes only If-Range.
	request := &http.Request{Method: r.Method, Header: make(http.Header)}
	var normalized []string
	for _, part := range ranges {
		normalized = append(normalized, fmt.Sprintf("%d-%d", part.start, part.end-1))
	}
	if len(normalized) != 0 {
		request.Header.Set("Range", "bytes="+strings.Join(normalized, ","))
	}
	http.ServeContent(w, request, file.Name, modTime, io.NewSectionReader(file, 0, size))
}

type byteRange struct{ start, end int64 }

func parseRangeNumber(value string) (int64, error) {
	n, err := strconv.ParseInt(value, 10, 64)
	if errors.Is(err, strconv.ErrRange) {
		// ParseInt gives the saturated bound. The file size will cap the end
		// of the range or mark its start unsatisfiable.
		return n, nil
	}
	return n, err
}

func parseByteRanges(value string, size int64) ([]byteRange, int, string) {
	unit, specs, ok := strings.Cut(value, "=")
	if !ok {
		return nil, 400, "Malformed range header"
	}
	if !strings.EqualFold(strings.TrimSpace(unit), "bytes") {
		return nil, 400, "Only support bytes range"
	}
	if strings.Count(specs, ",") >= 100 {
		return nil, 0, ""
	}
	var ranges []byteRange
	for _, spec := range strings.Split(specs, ",") {
		a, b, ok := strings.Cut(spec, "-")
		a, b = strings.TrimSpace(a), strings.TrimSpace(b)
		if !ok || (a == "" && b == "") {
			continue
		}
		start, end := int64(0), size
		if a == "" {
			n, err := parseRangeNumber(b)
			if err != nil {
				continue
			}
			if n <= 0 {
				return nil, 416, ""
			}
			start = size - min(size, n)
		} else {
			var err error
			start, err = parseRangeNumber(a)
			if err != nil {
				continue
			}
			if b != "" {
				n, err := parseRangeNumber(b)
				if err != nil {
					continue
				}
				if n < size {
					end = n + 1
				}
			}
		}
		if start < 0 || start >= size {
			return nil, 416, ""
		}
		if start >= end {
			return nil, 400, "Range header: start must be less than end"
		}
		ranges = append(ranges, byteRange{start, end})
	}
	if len(ranges) == 0 {
		return nil, 400, "Range header: range must be requested"
	}
	slices.SortFunc(ranges, func(a, b byteRange) int { return cmp.Compare(a.start, b.start) })
	merged := ranges[:1]
	for _, part := range ranges[1:] {
		last := &merged[len(merged)-1]
		if part.start <= last.end {
			last.end = max(last.end, part.end)
		} else {
			merged = append(merged, part)
		}
	}
	return merged, 0, ""
}
