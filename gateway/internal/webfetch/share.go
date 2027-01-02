package webfetch

import (
	"net/url"
	"regexp"
	"strings"

	"github.com/JohannesKaufmann/dom"
	"golang.org/x/net/html"
)

func weChatArticle(u *url.URL) bool {
	return u != nil && strings.EqualFold(u.Hostname(), "mp.weixin.qq.com") && (u.Path == "/s" || strings.HasPrefix(u.Path, "/s/"))
}

func xhsNote(u *url.URL) bool {
	host := strings.ToLower(u.Hostname())
	return (host == "www.xiaohongshu.com" || host == "xiaohongshu.com") &&
		(strings.HasPrefix(u.Path, "/explore/") || strings.HasPrefix(u.Path, "/discovery/item/"))
}

// These share links serve the public post in their mobile HTML. Choose per
// hop so a short link can enter or leave the mobile site without another GET.
func userAgent(u *url.URL) string {
	const wing = "Wing-WebFetch/1.0 (+https://github.com/lpdink/wing-agent)"
	if weChatArticle(u) || xhsNote(u) || strings.EqualFold(u.Hostname(), "xhslink.com") {
		return "Mozilla/5.0 (Linux; Android 10; Mobile) " + wing
	}
	return wing
}

func verificationPage(u *url.URL) bool {
	switch strings.ToLower(u.Hostname()) {
	case "mp.weixin.qq.com":
		return u.Path == "/mp/wappoc_appmsgcaptcha"
	case "www.xiaohongshu.com", "xiaohongshu.com":
		return u.Path == "/website-login/error"
	}
	return false
}

var initialArticleStyle = regexp.MustCompile(`(?i)^\s*visibility\s*:\s*hidden\s*;\s*opacity\s*:\s*0\s*;?\s*$`)

// WeChat fades in its server-rendered article on startup. Remove only that
// initial style, leaving hidden attributes, descendants and other styles alone.
func restoreWeChatArticle(n *html.Node) {
	if !dom.HasID(n, "js_content") || !dom.HasClass(n, "rich_media_content") {
		return
	}
	for i, attr := range n.Attr {
		if attr.Key == "style" && initialArticleStyle.MatchString(attr.Val) {
			n.Attr[i].Val = ""
		}
	}
}
