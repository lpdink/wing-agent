package httpapi

import (
	"bytes"
	"compress/gzip"
	"net/http"
	"strconv"
	"strings"
)

const gzipMinimum = 1024

func serveGzip(handler http.Handler, w http.ResponseWriter, r *http.Request) {
	if r.Method == http.MethodHead {
		handler.ServeHTTP(w, r)
		return
	}
	response := &gzipResponse{ResponseWriter: w, accept: strings.Contains(r.Header.Get("Accept-Encoding"), "gzip")}
	handler.ServeHTTP(response, r)
	response.finish()
}

type gzipResponse struct {
	http.ResponseWriter
	accept    bool
	status    int
	committed bool
	pending   []byte
	writer    *gzip.Writer
}

func (w *gzipResponse) Unwrap() http.ResponseWriter { return w.ResponseWriter }

func (w *gzipResponse) WriteHeader(status int) {
	if w.status != 0 {
		return
	}
	if status < 200 {
		w.ResponseWriter.WriteHeader(status)
		return
	}
	w.status = status
	if status == http.StatusPartialContent || status == http.StatusNoContent || status == http.StatusNotModified ||
		w.Header().Values("Content-Encoding") != nil || gzipExcluded(w.Header().Get("Content-Type")) {
		w.commit()
	}
}

func (w *gzipResponse) commit() {
	w.committed = true
	w.ResponseWriter.WriteHeader(w.status)
}

func (w *gzipResponse) Write(data []byte) (int, error) {
	if w.status == 0 {
		w.WriteHeader(http.StatusOK)
	}
	if w.committed {
		return w.body(data)
	}
	length, err := strconv.ParseInt(w.Header().Get("Content-Length"), 10, 64)
	if err == nil && length < gzipMinimum {
		w.commit()
		return w.body(data)
	}
	if len(w.pending)+len(data) < gzipMinimum && err != nil {
		w.pending = append(w.pending, data...)
		return len(data), nil
	}
	w.Header().Add("Vary", "Accept-Encoding")
	if w.accept && len(w.pending) == 0 && length == int64(len(data)) {
		var packed bytes.Buffer
		if err := writeGzip(&packed, data); err != nil {
			return 0, err
		}
		w.setContentEncoding(data)
		w.Header().Set("Content-Length", strconv.Itoa(packed.Len()))
		w.commit()
		_, err := packed.WriteTo(w.ResponseWriter)
		if err != nil {
			return 0, err
		}
		return len(data), nil
	}
	if err := w.startStreaming(data); err != nil {
		return 0, err
	}
	return w.body(data)
}

func (w *gzipResponse) setContentEncoding(sample []byte) {
	headers := w.Header()
	if len(sample) != 0 && headers.Values("Content-Type") == nil {
		headers.Set("Content-Type", http.DetectContentType(sample))
	}
	headers.Set("Content-Encoding", "gzip")
}

func (w *gzipResponse) startStreaming(sample []byte) error {
	if w.accept {
		if len(w.pending) != 0 {
			sample = w.pending
		}
		w.setContentEncoding(sample)
		w.Header().Del("Content-Length")
		w.writer = gzip.NewWriter(w.ResponseWriter)
	}
	w.commit()
	if len(w.pending) == 0 {
		return nil
	}
	_, err := w.body(w.pending)
	w.pending = nil
	return err
}

func (w *gzipResponse) body(data []byte) (int, error) {
	if w.writer != nil {
		return w.writer.Write(data)
	}
	return w.ResponseWriter.Write(data)
}

func (w *gzipResponse) Flush() { _ = w.FlushError() }

func (w *gzipResponse) FlushError() error {
	if w.status == 0 {
		w.WriteHeader(http.StatusOK)
	}
	if !w.committed {
		w.Header().Add("Vary", "Accept-Encoding")
		if err := w.startStreaming(nil); err != nil {
			return err
		}
	}
	if w.writer != nil {
		if err := w.writer.Flush(); err != nil {
			return err
		}
	}
	return http.NewResponseController(w.ResponseWriter).Flush()
}

func (w *gzipResponse) finish() {
	if w.status != 0 && !w.committed {
		w.commit()
		if len(w.pending) != 0 {
			_, _ = w.ResponseWriter.Write(w.pending)
		}
	}
	if w.writer != nil {
		_ = w.writer.Close()
	}
}

func writeGzip(dst *bytes.Buffer, data []byte) error {
	zip := gzip.NewWriter(dst)
	if _, err := zip.Write(data); err != nil {
		return err
	}
	return zip.Close()
}

func gzipExcluded(contentType string) bool {
	kind, _, _ := strings.Cut(contentType, ";")
	kind = strings.ToLower(strings.TrimSpace(kind))
	if strings.HasPrefix(kind, "audio/") || strings.HasPrefix(kind, "video/") || strings.HasPrefix(kind, "application/grpc+") {
		return true
	}
	switch kind {
	case "application/grpc", "application/gzip", "application/x-gzip", "application/zip", "font/woff", "font/woff2",
		"image/avif", "image/gif", "image/jpeg", "image/png", "image/webp", "text/event-stream":
		return true
	}
	return false
}
