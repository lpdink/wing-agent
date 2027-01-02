// Package webfetch reads a single public document in a fresh, anonymous session.
package webfetch

import (
	"bytes"
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"mime"
	"net"
	"net/http"
	"net/http/cookiejar"
	"net/url"
	"regexp"
	"strings"
	"time"
	"unicode/utf8"

	"golang.org/x/net/html/charset"
	"golang.org/x/net/publicsuffix"
)

const maxBody = 16 << 20

var (
	browsers   = make(chan struct{}, 2)
	fetchSlots = make(chan struct{}, 6)
	errShell   = errors.New("page showed only a loading, login or verification screen")
)

type Document struct {
	URL, Title, Markdown string
	Rendered             bool
	StaticFallback       bool // A browser attempt failed and the response still had readable text.
}

func Fetch(ctx context.Context, raw string) (Document, error) {
	u, err := url.Parse(raw)
	if err != nil || checkURL(u) != nil {
		return Document{}, errPublic
	}
	ctx, cancel := context.WithTimeout(ctx, 3*time.Minute)
	defer cancel()
	select {
	case fetchSlots <- struct{}{}:
		defer func() { <-fetchSlots }()
	case <-ctx.Done():
		return Document{}, ctx.Err()
	}
	o := newOutbound()
	defer o.close()
	return fetch(ctx, u, o, o.browser)
}

type renderer func(context.Context, string) (string, string, error)

func fetch(ctx context.Context, u *url.URL, transport http.RoundTripper, browse renderer) (Document, error) {
	doc, retry, err := get(ctx, u, transport)
	if ctx.Err() != nil {
		return Document{}, ctx.Err()
	}
	if !retry {
		return doc, err
	}
	select {
	case browsers <- struct{}{}:
		defer func() { <-browsers }()
	case <-ctx.Done():
		return Document{}, ctx.Err()
	}
	source, final, renderErr := browse(ctx, u.String())
	if renderErr == nil {
		resolved, e := url.Parse(final)
		if e != nil || checkURL(resolved) != nil {
			return Document{}, errPublic
		}
		var page Document
		page, renderErr = htmlDocument(source, resolved)
		if renderErr == nil && (err != nil || readingScore(page.Markdown) > readingScore(doc.Markdown)) {
			page.Rendered = true
			return page, nil
		}
	}
	if ctx.Err() != nil {
		return Document{}, ctx.Err()
	}
	if err == nil {
		doc.StaticFallback = renderErr != nil
		return doc, nil
	}
	return Document{}, fmt.Errorf("%w; browser: %v", err, renderErr)
}

// Weigh readable text and structure instead of rewarding long link targets.
func readingScore(md string) int {
	score := 0
	for line := range strings.Lines(md) {
		if strings.HasPrefix(line, "```") || strings.HasPrefix(line, "#") {
			score += 24
		}
		for {
			left, right, ok := strings.Cut(line, "](")
			score += utf8.RuneCountInString(left)
			if !ok {
				break
			}
			_, line, ok = strings.Cut(right, ")")
			if !ok {
				score += utf8.RuneCountInString(right)
				break
			}
		}
	}
	return score
}

func get(ctx context.Context, u *url.URL, transport http.RoundTripper) (Document, bool, error) {
	jar, _ := cookiejar.New(&cookiejar.Options{PublicSuffixList: publicsuffix.List})
	client := http.Client{Transport: transport, Jar: jar, Timeout: 22 * time.Second, CheckRedirect: func(r *http.Request, via []*http.Request) error {
		if len(via) >= 10 {
			return errors.New("too many redirects")
		}
		r.Header.Del("Referer")
		r.Header.Set("User-Agent", userAgent(r.URL))
		return checkURL(r.URL)
	}}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, u.String(), nil)
	if err != nil {
		return Document{}, false, errPublic
	}
	req.Header.Set("User-Agent", userAgent(req.URL))
	req.Header.Set("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
	res, err := client.Do(req)
	if err != nil {
		_, certError := errors.AsType[*tls.CertificateVerificationError](err)
		_, dnsError := errors.AsType[*net.DNSError](err)
		if res != nil || errors.Is(err, errPublic) || errors.Is(err, context.Canceled) || certError || dnsError {
			return Document{}, false, err
		}
		return Document{}, true, err
	}
	defer res.Body.Close()
	if s := res.StatusCode; s < 200 || s >= 300 || s == http.StatusPartialContent {
		return Document{}, (s == 403 || s == 503) && res.Header.Get("Retry-After") == "", fmt.Errorf("HTTP %d %s", s, http.StatusText(s))
	}
	data, err := readLimited(res.Body)
	if err != nil {
		return Document{}, false, err
	}
	base := res.Request.URL
	kind := res.Header.Get("Content-Type")
	mimeType, _, _ := mime.ParseMediaType(kind)
	if mimeType == "" {
		mimeType, _, _ = mime.ParseMediaType(http.DetectContentType(data))
	}
	doc := Document{URL: base.String()}
	switch {
	case mimeType == "application/pdf" || bytes.HasPrefix(data, []byte("%PDF-")):
		doc.Markdown, err = pdfMarkdown(ctx, data)
	case mimeType == "text/html" || mimeType == "application/xhtml+xml":
		text, e := decode(data, kind, true)
		if e != nil {
			return Document{}, false, e
		}
		doc, err = htmlDocument(text, base)
		// A mobile photo note can be complete with only an image and caption.
		photoNote := xhsNote(base) && strings.Contains(text, `id="normal_note_first_img"`) && strings.HasPrefix(doc.Markdown, "![](")
		short := !photoNote && readingScore(doc.Markdown) < 400 && bytes.Contains(bytes.ToLower(data), []byte("<script"))
		return doc, errors.Is(err, errShell) || (err == nil && (short || strings.HasPrefix(base.Fragment, "/"))), err
	case strings.HasPrefix(mimeType, "text/"), mimeType == "application/json", strings.HasSuffix(mimeType, "+json"),
		mimeType == "application/xml", strings.HasSuffix(mimeType, "+xml"), mimeType == "application/javascript",
		mimeType == "application/octet-stream" && strings.HasPrefix(http.DetectContentType(data), "text/plain"):
		doc.Markdown, err = decode(data, kind, false)
	default:
		return Document{}, false, fmt.Errorf("unsupported content type %q", mimeType)
	}
	if err == nil && strings.TrimSpace(doc.Markdown) == "" {
		err = errors.New("empty document")
	}
	return doc, false, err
}

func readLimited(r io.Reader) ([]byte, error) {
	data, err := io.ReadAll(io.LimitReader(r, maxBody+1))
	if len(data) > maxBody {
		return nil, errors.New("document exceeds 16 MiB limit")
	}
	return data, err
}

func decode(data []byte, kind string, html bool) (string, error) {
	// Only an HTML document can declare its encoding in a meta element. For
	// native text let the detector see at most the BOM and the HTTP header.
	sample := data
	if !html {
		sample = data[:min(3, len(data))]
	}
	enc, name, certain := charset.DetermineEncoding(sample, kind)
	if name != "utf-8" && (certain || name != "windows-1252" || !utf8.Valid(data)) {
		var err error
		data, err = readLimited(enc.NewDecoder().Reader(bytes.NewReader(data)))
		if err != nil {
			return "", err
		}
	}
	if bytes.IndexByte(data, 0) >= 0 || !utf8.Valid(data) {
		return "", errors.New("binary or malformed text response")
	}
	return strings.TrimPrefix(string(data), "\ufeff"), nil
}

func htmlDocument(text string, base *url.URL) (Document, error) {
	if verificationPage(base) {
		return Document{}, errors.New("site requires login or verification")
	}
	title, md, err := extract(text, base)
	if err != nil {
		return Document{}, err
	}
	title = strings.Join(strings.Fields(title), " ")
	md = strings.TrimSpace(md)
	if len(md) < 5000 && (missingPage.MatchString(title) || missingPage.MatchString(md)) {
		return Document{}, errors.New("page reports that the requested document was not found")
	}
	if md == "" || blocked(title, md) {
		return Document{}, errShell
	}
	return Document{URL: base.String(), Title: title, Markdown: md}, nil
}

// Some sites serve the same missing-page template with HTTP 200 and 404.
var missingPage = regexp.MustCompile(`(?i)^(?:#+\s*)?(?:404(?:[ :–—-]+(?:page )?not found)?|(?:this )?page (?:not found|cannot be found)|页面不存在)(?:$|[\r\n]| [|–—-] )`)

func blocked(title, md string) bool {
	t := strings.ToLower(title)
	for _, s := range []string{
		"just a moment...", "attention required! | cloudflare", "请稍候…", "安全验证", "视频去哪了呢？",
		"robot check", "verify you are human", "checking your browser",
	} {
		if strings.HasPrefix(t, s) {
			return true
		}
	}
	if len(md) > 3000 {
		return false
	}
	for strings.HasPrefix(md, "#") {
		line, tail, _ := strings.Cut(md, "\n")
		if !strings.HasPrefix(strings.TrimLeft(line, "#"), " ") {
			break
		}
		md = strings.TrimSpace(tail)
	}
	if md == "" {
		return true
	}
	switch t {
	case "access denied", "captcha", "login required", "security check", "登录", "sign in", "log in":
		return true
	}
	m := strings.ToLower(md)
	if t == "安全限制" && strings.Contains(m, "switch to a secure network and retry") ||
		strings.HasPrefix(m, "当前环境异常，完成验证后即可继续访问") && strings.Contains(m, "去验证") {
		return true
	}
	switch strings.Trim(m, "# .…!\t\n") {
	case "loading", "加载中", "正在加载", "载入中", "please wait", "sign in", "log in", "登录", "enable javascript":
		return true
	}
	for _, s := range []string{
		"checking your browser", "verify you are human", "enable javascript and cookies to continue",
		"enable js and disable any ad blocker", "enable javascript to run this app", "you've been blocked by network security",
		"sign in to continue", "log in to continue", "正在进行安全验证", "请完成安全验证", "请您登录后查看更多",
		"载入中 ...", "正在加载...", "please enable javascript to continue",
	} {
		if strings.Contains(m, s) {
			return true
		}
	}
	return false
}
