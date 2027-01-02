package webfetch

import (
	"errors"
	"io"
	"net/url"
	"regexp"
	"strings"

	"github.com/JohannesKaufmann/dom"
	"github.com/JohannesKaufmann/html-to-markdown/v2/converter"
	"github.com/JohannesKaufmann/html-to-markdown/v2/plugin/base"
	"github.com/JohannesKaufmann/html-to-markdown/v2/plugin/commonmark"
	"github.com/JohannesKaufmann/html-to-markdown/v2/plugin/table"
	"golang.org/x/net/html"
	"golang.org/x/net/html/atom"
)

var markdownConverter = newMarkdownConverter()

func newMarkdownConverter() *converter.Converter {
	c := converter.NewConverter(converter.WithPlugins(
		base.NewBasePlugin(),
		commonmark.NewCommonmarkPlugin(
			commonmark.WithLinkEmptyHrefBehavior(commonmark.LinkBehaviorSkip),
			commonmark.WithLinkEmptyContentBehavior(commonmark.LinkBehaviorSkip),
			commonmark.WithListEndComment(false)),
		table.NewTablePlugin(
			table.WithCellPaddingBehavior(table.CellPaddingBehaviorMinimal),
			table.WithNewlineBehavior(table.NewlineBehaviorPreserve)),
	))
	c.Register.RendererFor("math", converter.TagTypeInline, renderMath, converter.PriorityEarly)
	return c
}

var errDOMLimit = errors.New("HTML exceeds WebFetch DOM limits")

// Preflight the HTML before allocating a node and attribute slice for every tag.
func checkMarkup(source string) error {
	if len(source) > maxBody {
		return errDOMLimit
	}
	z := html.NewTokenizer(strings.NewReader(source))
	z.SetMaxBuf(8 << 20)
	attrs := 0
	for tokens := 0; tokens < 240000; tokens++ {
		switch z.Next() {
		case html.ErrorToken:
			if z.Err() == io.EOF {
				return nil
			}
			return errDOMLimit
		case html.StartTagToken, html.SelfClosingTagToken:
			_, more := z.TagName()
			for i := 0; more; i++ {
				attrs++
				if i >= 512 || attrs > 300000 {
					return errDOMLimit
				}
				_, _, more = z.TagAttr()
			}
		}
	}
	return errDOMLimit
}

func extract(source string, base *url.URL) (Document, error) {
	var title string
	if err := checkMarkup(source); err != nil {
		return Document{}, err
	}
	doc, err := html.Parse(strings.NewReader(source))
	if err != nil {
		return Document{}, err
	}
	original := base
	wechat := weChatArticle(original)
	var body, firstImage *html.Node
	tabs := make(map[string]bool)
	var baseSet bool
	count := 0
	for n := range doc.Descendants() {
		count++
		if count > 120000 {
			return Document{}, errDOMLimit
		}
		switch n.DataAtom {
		case atom.Img:
			if dom.HasID(n, "normal_note_first_img") {
				firstImage = n
			}
		case atom.Div:
			if wechat {
				restoreWeChatArticle(n)
			}
		case atom.Title:
			if n.Parent.DataAtom == atom.Head && title == "" {
				title = htmlLine(dom.CollectText(n))
			}
		case atom.Base:
			if n.Parent.DataAtom == atom.Head && !baseSet {
				if u := resolveWebURL(base, htmlAttr(n, "href")); u != nil {
					base = u
					baseSet = true
				}
			}
		case atom.Body:
			body = n
		case atom.A, atom.Button:
			if htmlAttr(n, "role") == "tab" && htmlAttr(n, "aria-selected") == "false" && htmlAttr(n, "aria-controls") != "" {
				tabs[htmlAttr(n, "aria-controls")] = true
			}
		}
	}
	if body == nil || hidden(body) || hidden(body.Parent) {
		return Document{Title: title}, nil
	}
	p := extractPage{base: base, original: original, tabs: tabs}
	if err := p.clean(body, 0); err != nil {
		return Document{}, err
	}
	root := readingArea(body)
	if title == "" {
		for n := range root.Descendants() {
			if n.DataAtom == atom.H1 {
				title = htmlLine(dom.CollectText(n))
				break
			}
		}
	}
	includeNotes(body, root)
	dom.RemoveNode(root)
	photoNote := firstImage != nil && xhsNote(original) && hasPhotoCaption(root, firstImage)
	out, err := markdownConverter.ConvertNode(root, converter.WithMaxBytes(24<<20))
	return Document{Title: title, Markdown: string(out), photoNote: photoNote}, err
}

func htmlAttr(n *html.Node, key string) string { return dom.GetAttributeOr(n, key, "") }
func htmlLine(s string) string                 { return strings.Join(strings.Fields(s), " ") }

var hiddenStyle = regexp.MustCompile(`(?i)(?:^|;)\s*(?:display\s*:\s*none|visibility\s*:\s*(?:hidden|collapse))\b`)
var clutter = regexp.MustCompile(`(?i)(?:^|\s)(?:` +
	`nav|navigation|navbar|menu|toc|sitebreadcrumb|breadcrumbs?|sidebar(?:-box)?|site-header|site-footer|` +
	`cookie-(?:banner|notice|consent)|ad|ads|advertisement|social-share|share-buttons|copy-button|copy-code|` +
	`headerlink|header-anchor|pilcrow|skip-link|language-name|katex-html|sr-only|visually-hidden|hidden|` +
	`globalnav|mw-indicators|mw-editsection|vector-dropdown|navbox|catlinks|article-footer__links|` +
	`related|related-posts|related-articles|recommended|recommendations|labstabs|pagination|share-tools)(?:$|\s)`)

func omit(n *html.Node) bool {
	switch n.DataAtom {
	case atom.Script, atom.Style, atom.Template, atom.Noscript, atom.Iframe, atom.Svg, atom.Canvas, atom.Object,
		atom.Link, atom.Meta, atom.Input, atom.Select, atom.Textarea, atom.Button, atom.Nav, atom.Dialog, atom.Base:
		return true
	}
	if n.DataAtom == atom.Footer || htmlAttr(n, "role") == "contentinfo" {
		if !withinArticle(n) && !isNotes(n) && !dom.ContainsNode(n, isNotes) {
			return true
		}
	}
	switch htmlAttr(n, "role") {
	case "navigation", "search", "banner", "dialog", "alertdialog", "tooltip", "menubar", "menu", "toolbar":
		return true
	}
	return hidden(n) || clutter.MatchString(htmlAttr(n, "class")) || clutter.MatchString(htmlAttr(n, "id"))
}

func hidden(n *html.Node) bool {
	_, ok := dom.GetAttribute(n, "hidden")
	return ok || strings.EqualFold(htmlAttr(n, "aria-hidden"), "true") || hiddenStyle.MatchString(htmlAttr(n, "style"))
}

func withinArticle(n *html.Node) bool {
	for a := range n.Ancestors() {
		if a.DataAtom == atom.Article || htmlAttr(a, "role") == "article" {
			return true
		}
	}
	return false
}

type extractPage struct {
	base, original *url.URL
	tabs           map[string]bool
	urlBytes       int
}

func (p *extractPage) inactivePanel(n *html.Node) bool {
	return htmlAttr(n, "role") == "tabpanel" && p.tabs[htmlAttr(n, "id")]
}

func (p *extractPage) clean(parent *html.Node, depth int) error {
	if depth > 128 {
		return errDOMLimit
	}
	_, open := dom.GetAttribute(parent, "open")
	closed := parent.DataAtom == atom.Details && !open
	for n := parent.FirstChild; n != nil; {
		next := n.NextSibling
		switch {
		case closed && n.DataAtom != atom.Summary:
			parent.RemoveChild(n)
		case n.Type == html.TextNode:
		case n.Type != html.ElementNode || omit(n) || p.inactivePanel(n):
			parent.RemoveChild(n)
		default:
			if err := p.clean(n, depth+1); err != nil {
				return err
			}
			switch n.DataAtom {
			case atom.A, atom.Img:
				p.link(n)
				if p.urlBytes > 12<<20 {
					return errDOMLimit
				}
			case atom.Table:
				normalizeTable(n)
			case atom.Span:
				normalizeMath(n)
			case atom.Div:
				if dom.HasClass(n, "example_code") {
					n.Data, n.DataAtom = "pre", atom.Pre
					for c := range n.ChildNodes() {
						if c.Type == html.TextNode && strings.TrimSpace(c.Data) == "" && strings.Contains(c.Data, "\n") {
							c.Data = ""
						}
					}
				}
			}
		}
		n = next
	}
	return nil
}

func resolveWebURL(base *url.URL, raw string) *url.URL {
	raw = strings.TrimSpace(raw)
	if raw == "" || raw == "#" || len(raw) > 4096 {
		return nil
	}
	u, err := url.Parse(raw)
	if err != nil {
		return nil
	}
	if base != nil {
		u = base.ResolveReference(u)
	}
	if (u.Scheme != "http" && u.Scheme != "https") || u.Hostname() == "" || u.User != nil {
		return nil
	}
	return u
}

func (p *extractPage) link(n *html.Node) {
	if n.DataAtom == atom.Img {
		alt := htmlLine(htmlAttr(n, "alt"))
		_, hasAlt := dom.GetAttribute(n, "alt")
		if alt == "" && hasAlt && n.Parent.DataAtom != atom.Figure ||
			strings.EqualFold(htmlAttr(n, "data-component"), "avatar") || dom.HasClass(n, "avatar") ||
			htmlAttr(n, "width") == "1" || htmlAttr(n, "height") == "1" {
			dom.RemoveNode(n)
			return
		}
		var u *url.URL
		for _, k := range []string{"data-src", "data-original", "src"} {
			if u = resolveWebURL(p.base, htmlAttr(n, k)); u != nil {
				break
			}
		}
		if u == nil {
			dom.ReplaceNode(n, &html.Node{Type: html.TextNode, Data: alt})
			return
		}
		src := u.String()
		p.urlBytes += len(src)
		n.Attr = []html.Attribute{{Key: "alt", Val: alt}, {Key: "src", Val: src}}
		return
	}
	raw := htmlAttr(n, "href")
	self := dom.HasClass(n, "selfRef") || dom.HasClass(n, "header")
	n.Attr = nil
	if strings.HasPrefix(raw, "#") && (raw[1:] == htmlAttr(n.Parent, "id") || self) {
		return
	}
	if u := resolveWebURL(p.base, raw); u != nil {
		href := u.String()
		// Keep local citations compact, but respect a base pointing to another document.
		if original := p.original; original != nil && u.Fragment != "" && u.Scheme == original.Scheme && u.Host == original.Host && u.EscapedPath() == original.EscapedPath() && u.RawQuery == original.RawQuery {
			href = "#" + u.EscapedFragment()
		}
		if len(href) > 512 {
			return
		}
		p.urlBytes += len(href)
		n.Attr = []html.Attribute{{Key: "href", Val: href}}
	}
}

// Single-row layout tables and discussion threads often use empty spacer cells.
// Let their contents flow as blocks instead of manufacturing empty headers.
func normalizeTable(n *html.Node) {
	rows := 0
	rich := false
	for c := range n.Descendants() {
		switch c.DataAtom {
		case atom.Caption:
			if c.Parent == n {
				n.RemoveChild(c)
				c.Data, c.DataAtom = "p", atom.P
				n.Parent.InsertBefore(c, n)
			}
			return
		case atom.Th, atom.Thead:
			return
		case atom.Tr:
			rows++
		case atom.Table, atom.P, atom.Div:
			rich = true
		}
	}
	if rich || rows == 1 && htmlAttr(n, "border") == "0" {
		n.Attr = append(n.Attr, html.Attribute{Key: "role", Val: "presentation"})
	}
}
