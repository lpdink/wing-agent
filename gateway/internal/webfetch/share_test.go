package webfetch

import (
	"context"
	"net/http"
	"net/url"
	"strings"
	"testing"
)

func TestShareRedirects(t *testing.T) {
	steps := []struct {
		url    string
		mobile bool
	}{
		{"https://article.example/start", false},
		{"https://xhslink.com/o/link", true},
		{"https://www.xiaohongshu.com/explore/note", true},
		{"https://www.xiaohongshu.com/discovery/item/note", true},
		{"https://MP.WEIXIN.QQ.COM:443/s?article=1", true},
		{"https://mp.weixin.qq.com.example/s/post", false},
	}
	calls := 0
	transport := fixture(func(w http.ResponseWriter, r *http.Request) {
		step := steps[calls]
		ua := r.UserAgent()
		if r.URL.String() != step.url || strings.Contains(ua, "Mobile") != step.mobile || !strings.Contains(ua, "Wing-WebFetch/") || r.Referer() != "" {
			t.Fatalf("unexpected request %s %v", r.URL, r.Header)
		}
		calls++
		if calls < len(steps) {
			http.Redirect(w, r, steps[calls].url, http.StatusFound)
			return
		}
		response(200, "text/plain", "done")(w, r)
	})
	doc, retry, err := get(t.Context(), articleURL, transport)
	if calls != len(steps) || err != nil || retry || doc.Markdown != "done" {
		t.Fatalf("calls=%d doc=%+v retry=%t err=%v", calls, doc, retry, err)
	}
}

func TestWeChatArticleVisibility(t *testing.T) {
	const body = `<h1>标题</h1><div class="rich_media_content extra" id="js_content" style="visibility: hidden; opacity: 0; "><p>正文</p><span hidden>draft</span><div style="visibility:hidden">draft</div></div><p>尾注</p>`
	u := &url.URL{Scheme: "https", Host: "mp.weixin.qq.com", Path: "/s/post"}
	for _, tc := range []struct {
		base    *url.URL
		html    string
		visible bool
	}{
		{u, body, true},
		{articleURL, `<base href="https://mp.weixin.qq.com/s/post">` + body, false},
		{u, strings.Replace(body, "js_content", "other", 1), false},
		{u, strings.Replace(body, "rich_media_content", "other", 1), false},
		{u, strings.Replace(body, "opacity: 0;", "display:none;", 1), false},
		{u, strings.Replace(body, "<div ", `<div aria-hidden="true" `, 1), false},
	} {
		doc, err := htmlDocument(tc.html, tc.base)
		if err != nil || strings.Contains(doc.Markdown, "正文") != tc.visible || strings.Contains(doc.Markdown, "draft") {
			t.Errorf("%s visible=%t: %+v %v", tc.base, tc.visible, doc, err)
		}
	}
}

func TestShareVerification(t *testing.T) {
	for _, raw := range []string{"https://www.xiaohongshu.com/website-login/error?redirectPath=private", "https://mp.weixin.qq.com/mp/wappoc_appmsgcaptcha?target_url=private"} {
		u, _ := url.Parse(raw)
		body := strings.Repeat("unrelated page chrome ", 200)
		if _, retry, err := get(t.Context(), u, response(200, "text/html", body)); err == nil || retry || !strings.Contains(err.Error(), "verification") || strings.Contains(err.Error(), "private") {
			t.Errorf("accepted verification page or leaked redirect: %v retry=%t", err, retry)
		}
		doc, err := fetch(t.Context(), articleURL, response(200, "text/html", "<script></script>preview"), func(context.Context, string) (string, string, error) { return body, raw, nil })
		if err != nil || !doc.StaticFallback || doc.Markdown != "preview" {
			t.Fatalf("lost preview: %+v %v", doc, err)
		}
	}
}
