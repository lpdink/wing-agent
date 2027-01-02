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
		if calls >= len(steps) {
			t.Fatalf("unexpected request %d to %s", calls+1, r.URL)
		}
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
		for _, resp := range []fixture{response(200, "text/html", body), response(200, "text/plain", body), response(403, "text/html", body)} {
			if _, retry, err := get(t.Context(), u, resp); err != errVerification || retry {
				t.Errorf("verification response: %v retry=%t", err, retry)
			}
		}
		doc, err := fetch(t.Context(), articleURL, response(200, "text/html", "<script></script>preview"), func(context.Context, string) (string, string, error) { return body, raw, nil })
		if err != nil || !doc.StaticFallback || doc.Markdown != "preview" {
			t.Fatalf("lost preview: %+v %v", doc, err)
		}
	}
}

func TestShareVerificationTemplatesAreSiteSpecific(t *testing.T) {
	for _, tc := range []struct{ raw, body string }{
		{"https://www.xiaohongshu.com/explore/1", `<title>安全限制</title><p>IP at risk. Switch to a secure network and retry.</p>`},
		{"https://mp.weixin.qq.com/s/post", `<h2>环境异常</h2><p>当前环境异常，完成验证后即可继续访问。</p><a href="/verify">去验证</a>`},
	} {
		u, _ := url.Parse(tc.raw)
		if _, retry, err := get(t.Context(), u, response(200, "text/html", tc.body)); err != errVerification || retry {
			t.Errorf("%s: %v retry=%t", u, err, retry)
		}
		doc, retry, err := get(t.Context(), articleURL, response(200, "text/html", tc.body+"<p>Help article</p>"))
		if err != nil || retry || !strings.Contains(doc.Markdown, "Help article") {
			t.Errorf("rejected help article: %+v retry=%t %v", doc, retry, err)
		}
	}
}

func TestSharePhotoNeedsVisibleCaption(t *testing.T) {
	u, _ := url.Parse("https://www.xiaohongshu.com/discovery/item/123")
	const image = `<img id="normal_note_first_img" src="/cover.jpg">`
	const caption = `<div class="author-desc"><div class="author-desc-content">Caption</div></div>`
	if doc, retry, err := get(t.Context(), u, response(200, "text/html", image+caption+`<script></script>`)); err != nil || retry || !strings.Contains(doc.Markdown, "Caption") {
		t.Fatalf("complete static note: %+v retry=%t %v", doc, retry, err)
	}
	if doc, err := extract(image+caption, nil); err != nil || doc.photoNote {
		t.Fatalf("treated unscoped markup as a note: %+v %v", doc, err)
	}
	for _, body := range []string{
		image,
		image + `<div class="author-desc">Author profile</div>`,
		image + `<div class="author-desc-content">Unrelated description</div>`,
		image + `<div hidden>` + caption + `</div>`,
		`<img src="/banner.jpg"><script>const template = '` + image + `';</script>` + caption,
		image + `<main>` + caption + `</main>`,
	} {
		doc, err := fetch(t.Context(), u, response(200, "text/html", body+`<script></script>`), func(context.Context, string) (string, string, error) {
			return image + `<p>Actual caption from hydration</p>`, u.String(), nil
		})
		if err != nil || !doc.Rendered || !strings.Contains(doc.Markdown, "Actual caption") {
			t.Errorf("lost dynamic caption: %+v %v", doc, err)
		}
	}
}
