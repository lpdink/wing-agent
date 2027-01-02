package webfetch

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

type fixture func(http.ResponseWriter, *http.Request)

func (f fixture) RoundTrip(r *http.Request) (*http.Response, error) {
	w := httptest.NewRecorder()
	f(w, r)
	res := w.Result()
	res.Request = r
	return res, nil
}
func response(status int, kind, text string) fixture {
	return func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", kind)
		w.WriteHeader(status)
		io.WriteString(w, text)
	}
}

var articleURL = &url.URL{Scheme: "https", Host: "article.example", Path: "/start"}

func TestResponseTypes(t *testing.T) {
	for _, tc := range []struct{ kind, body, want string }{
		{"text/markdown", "\xef\xbb\xbf# Hi\n\n    a\n", "# Hi\n\n    a\n"},
		{"text/plain; charset=iso-8859-1", "caf\xe9", "café"},
		{"text/plain", strings.Repeat("x", 1050) + "中文", "中文"},
		{"text/html", `<meta charset="gbk"><p>` + "\xd6\xd0\xce\xc4</p>", "中文"},
		{"application/json", `{"number":9007199254740993}`, `{"number":9007199254740993}`},
		{"application/rss+xml", "<rss>Text</rss>", "<rss>Text</rss>"},
		{"", "<!doctype html><h1>Hello</h1><p>World</p>", "# Hello\n\nWorld"},
	} {
		doc, retry, err := get(t.Context(), articleURL, response(200, tc.kind, tc.body))
		if err != nil || retry || !strings.HasSuffix(doc.Markdown, tc.want) {
			t.Errorf("%s got %q retry %t err %v", tc.kind, doc.Markdown, retry, err)
		}
	}
}

func TestStaticFailures(t *testing.T) {
	warmPDFCompiler(t)
	for _, tc := range []struct {
		status             int
		kind, body, reason string
	}{
		{429, "text/html", "slow down", "429"},
		{401, "text/html", "login", "401"},
		{206, "text/plain", "bytes", "206"},
		{404, "text/plain", "gone", "404"},
		{200, "image/webp", "bytes", "unsupported"},
		{200, "text/plain", "data\x00", "binary"},
		{204, "text/plain", "", "empty"},
		{200, "application/pdf", "broken", "PDF"},
	} {
		_, retry, err := get(t.Context(), articleURL, response(tc.status, tc.kind, tc.body))
		if err == nil || !strings.Contains(err.Error(), tc.reason) || retry {
			t.Errorf("%+v: %v retry %t", tc, err, retry)
		}
	}
	if _, err := readLimited(strings.NewReader(strings.Repeat("x", maxBody+1))); err == nil {
		t.Fatal("oversized response accepted")
	}
}

func TestRedirects(t *testing.T) {
	calls := 0
	r := fixture(func(w http.ResponseWriter, r *http.Request) {
		calls++
		if r.URL.Path == "/start" {
			if r.Header.Get("Cookie") != "" {
				t.Fatal("reused cookies")
			}
			http.SetCookie(w, &http.Cookie{Name: "test", Value: "ok"})
			http.Redirect(w, r, "/dir/index", http.StatusFound)
			return
		}
		if r.Header.Get("Cookie") != "test=ok" || r.Referer() != "" {
			t.Errorf("headers %v", r.Header)
		}
		response(200, "text/html", `<title>  A   B </title><main><a href="other">More</a></main>`)(w, r)
	})
	for range 2 {
		doc, retry, err := get(t.Context(), articleURL, r)
		if err != nil || retry || doc.Title != "A B" || !strings.HasSuffix(doc.URL, "/dir/index") || !strings.Contains(doc.Markdown, "https://article.example/dir/other") {
			t.Fatalf("%+v, %v", doc, err)
		}
	}
	if calls != 4 {
		t.Fatal(calls)
	}
	for _, dest := range []string{"http://localhost/test", "https://user:secret@example.org", "/start"} {
		_, retry, err := get(t.Context(), articleURL, fixture(func(w http.ResponseWriter, r *http.Request) { http.Redirect(w, r, dest, http.StatusFound) }))
		if err == nil || retry {
			t.Errorf("redirect %s accepted/retried", dest)
		}
	}
}

func TestBrowserSelection(t *testing.T) {
	for _, tc := range []struct {
		status              int
		body, dynamic, want string
		rendered            bool
	}{
		{200, "<p>Loading...</p>", "<p>new</p>", "new", true},
		{200, "<title>Just a moment...</title>verify", "", "", false},
		{200, "<script></script>old", "", "old", false},
		{200, "<script></script>old", "more content", "more content", true},
		{200, "<script></script>old", "no", "old", false},
		{403, "denied", "article", "article", true},
		{503, "busy", "<p>Sign in to continue</p>", "", false},
	} {
		doc, err := fetch(t.Context(), articleURL, response(tc.status, "text/html", tc.body), func(_ context.Context, u string) (string, string, error) {
			if tc.dynamic == "" {
				return "", "", errors.New("unavailable")
			}
			return tc.dynamic, u, nil
		})
		if doc.StaticFallback != (tc.dynamic == "" && tc.want != "") {
			t.Errorf("incorrect static fallback for %+v: %+v", tc, doc)
		}
		if tc.dynamic == "" && tc.want == "" && (err == nil || !strings.Contains(err.Error(), "browser: unavailable")) {
			t.Errorf("missing browser failure: %v", err)
		}
		if doc.Markdown != tc.want || doc.Rendered != tc.rendered || (tc.want == "") != (err != nil) {
			t.Errorf("%+v => %+v %v", tc, doc, err)
		}
	}
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, err := Fetch(ctx, articleURL.String()); !errors.Is(err, context.Canceled) {
		t.Errorf("cancel: %v", err)
	}
}

func TestFailureTemplatesAndBoundaries(t *testing.T) {
	for _, body := range []string{`<title>404</title><main>Try another address.</main>`, `<h1>This page cannot be found</h1><p>See the home page.</p>`, `<h1>页面不存在</h1>`} {
		_, retry, err := get(t.Context(), articleURL, response(200, "text/html", body))
		if err == nil || retry || !strings.Contains(err.Error(), "not found") {
			t.Fatalf("unexpected %v retry %t", err, retry)
		}
	}
	for _, body := range []string{
		`<title>Sign in</title><main>Account</main>`, `<h1>Title alone</h1>`, `<main>请完成安全验证</main>`,
		`<title>安全限制</title><p>IP at risk. Switch to a secure network and retry.</p>`,
		`<h2>环境异常</h2><p>当前环境异常，完成验证后即可继续访问。</p><a href="/verify">去验证</a>`,
	} {
		if _, err := htmlDocument(body, articleURL); !errors.Is(err, errShell) {
			t.Errorf("accepted %s", body)
		}
	}
	for _, body := range []string{`<title>Security checklist</title><p>Inspect logs.</p>`, `<h1>404 errors explained</h1><p>An article about status codes.</p>`, `<p>` + strings.Repeat("loading... in examples ", 200) + `</p>`} {
		if _, err := htmlDocument(body, articleURL); err != nil {
			t.Error(err)
		}
	}
	if _, err := htmlDocument(strings.Repeat("x", maxBody+1), articleURL); err == nil {
		t.Error("oversized HTML")
	}
	if _, err := htmlDocument(strings.Repeat("<span>", 140), articleURL); err == nil {
		t.Error("excessive nesting")
	}
	if _, err := Fetch(t.Context(), "http://%zz"); err == nil {
		t.Fatal("invalid URL")
	}
	if _, _, err := get(t.Context(), articleURL, response(200, "text/html", "\x00")); err == nil {
		t.Fatal("binary HTML")
	}
	if _, err := fetch(t.Context(), articleURL, response(403, "text/html", ""), func(context.Context, string) (string, string, error) { return "private", "http://127.0.0.1/", nil }); !errors.Is(err, errPublic) {
		t.Fatal(err)
	}
	if readingScore("[a]("+strings.Repeat("x", 1000)+")") >= readingScore("A much longer text ](unfinished") {
		t.Fatal("long destination outranked content")
	}
}

func TestCancelStopsRenderingAndReleasesSlots(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	_, err := fetch(ctx, articleURL, response(200, "text/html", "<script>go()</script>"), func(context.Context, string) (string, string, error) { cancel(); return "", "", context.Canceled })
	if !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
	if _, err := fetch(ctx, articleURL, response(200, "text/html", "<p>cached</p>"), nil); !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
	if len(browsers) != 0 {
		t.Fatal("render slot leaked")
	}
}

func TestPageSelectionUsesVisibleBody(t *testing.T) {
	for _, source := range []string{
		`<h1>Reports</h1><p>Loading...</p><script>load()</script>`,
		`<h2>Reports</h2>`, `<body hidden><p>Temporary preview</p>`,
		`<html style="display:none"><body>Private draft</body></html>`,
		`<body aria-hidden="true"><p>placeholder</p></body>`,
	} {
		static := response(200, "text/html", source)
		doc, err := fetch(t.Context(), articleURL, static, func(_ context.Context, u string) (string, string, error) { return "<h1>Reports</h1><p>42</p>", u, nil })
		if err != nil || !doc.Rendered || doc.Markdown != "# Reports\n\n42" {
			t.Fatal(source, doc, err)
		}
		_, err = fetch(t.Context(), articleURL, static, func(context.Context, string) (string, string, error) { return "", "", errors.New("offline") })
		if !errors.Is(err, errShell) {
			t.Fatal(source, err)
		}
	}
	doc, err := htmlDocument(`<h1>Headline</h1><p>Lead.</p><main><p>Loading... is a placeholder.</p></main>`, articleURL)
	if err != nil || doc.Title != "Headline" || doc.Markdown != "# Headline\n\nLead.\n\nLoading... is a placeholder." {
		t.Fatal(doc, err)
	}
}

func TestDeclaredEncodingIsDocumentSpecific(t *testing.T) {
	for _, tc := range []struct{ kind, body string }{
		{"text/markdown", "# 中文教程\n```html\n<meta charset=gbk>\n```"},
		{"application/json", `{"language":"中文","example":"<meta charset=gbk>"}`},
		{"text/plain", `中文<meta charset=gbk>`},
	} {
		doc, _, err := get(t.Context(), articleURL, response(200, tc.kind, tc.body))
		if err != nil || doc.Markdown != tc.body {
			t.Fatal(doc, err)
		}
	}
	doc, _, err := get(t.Context(), articleURL, response(200, "", "<html><meta charset=gbk><p>\xd6\xd0\xce\xc4</p>"))
	if err != nil || doc.Markdown != "中文" {
		t.Fatal(doc, err)
	}
}

func TestConcurrentPages(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	const calls = 8
	for _, dynamic := range []bool{false, true} {
		var active atomic.Int32
		limit := int32(6)
		if dynamic {
			limit = 2
		}
		ready := make(chan struct{})
		release := sync.OnceFunc(func() { close(ready) })
		// Hold the first group until every slot is occupied, without relying on timing.
		wait := func() {
			n := active.Add(1)
			defer active.Add(-1)
			if n > limit {
				t.Errorf("concurrent calls %d exceed %d", n, limit)
			}
			if n == limit {
				release()
			}
			select {
			case <-ready:
			case <-ctx.Done():
			}
		}
		done := make(chan error, calls)
		content := func(path string) string { return fmt.Sprintf("<main><h1>Page</h1><p>Value %s</p></main>", path) }
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			wait()
			w.Header().Set("Content-Type", "text/html")
			io.WriteString(w, content(r.URL.Path))
		}))
		testProxyEnv(t, server.URL)
		for i := range calls {
			go func() {
				u := &url.URL{Scheme: "http", Host: "public.example", Path: fmt.Sprintf("/%d", i)}
				var d Document
				var err error
				if dynamic {
					d, err = fetch(ctx, u, response(200, "text/html", "Loading..."), func(_ context.Context, raw string) (string, string, error) {
						wait()
						return content(u.Path), raw, nil
					})
				} else {
					d, err = Fetch(ctx, u.String())
				}
				if err == nil && (d.Rendered != dynamic || d.URL != u.String() || d.Markdown != "# Page\n\nValue "+u.Path) {
					err = fmt.Errorf("%s returned %+v", u, d)
				}
				done <- err
			}()
		}
		for range calls {
			if err := <-done; err != nil {
				t.Error(err)
			}
		}
		server.Close()
		if len(fetchSlots) != 0 || len(browsers) != 0 || ctx.Err() != nil {
			t.Fatalf("fetch slots %d render slots %d: %v", len(fetchSlots), len(browsers), ctx.Err())
		}
	}
}
