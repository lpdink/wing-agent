package webfetch

import (
	"strings"

	"github.com/JohannesKaufmann/dom"
	"github.com/JohannesKaufmann/html-to-markdown/v2/converter"
	"golang.org/x/net/html"
	"golang.org/x/net/html/atom"
)

// Prefer the author's TeX. KaTeX also emits a presentation tree whose text
// would duplicate the formula and lose fractions and script positions.
func renderMath(_ converter.Context, w converter.Writer, n *html.Node) converter.RenderStatus {
	tex := htmlAttr(n, "alttext")
	for c := range n.Descendants() {
		if c.Data == "annotation" && strings.Contains(strings.ToLower(htmlAttr(c, "encoding")), "tex") {
			tex = dom.CollectText(c)
			break
		}
	}
	if tex == "" {
		var b strings.Builder
		mathText(&b, n)
		tex = b.String()
	}
	tex = strings.TrimSpace(tex)
	if tex != "" {
		display := htmlAttr(n, "display") == "block" || dom.HasClass(n, "display")
		for a := range n.Ancestors() {
			if dom.HasClass(a, "katex-display") {
				display = true
				break
			}
		}
		if display {
			w.WriteString("\n\n$$\n" + tex + "\n$$\n\n")
		} else {
			w.WriteString("$" + tex + "$")
		}
	}
	return converter.RenderSuccess
}

// Preserve common MathML operators, falling back to token order for others.
func mathText(b *strings.Builder, n *html.Node) {
	if n.Type == html.TextNode {
		b.WriteString(strings.TrimSpace(n.Data))
		return
	}
	switch n.Data {
	case "annotation", "annotation-xml":
		return
	case "mfrac":
		b.WriteString(`\frac`)
	case "msqrt":
		b.WriteString(`\sqrt{`)
	}
	i := 0
	for c := range n.ChildNodes() {
		if c.Type == html.TextNode && strings.TrimSpace(c.Data) == "" {
			continue
		}
		wrap := n.Data == "mfrac" || i > 0 && (n.Data == "msup" || n.Data == "msub" || n.Data == "msubsup")
		if wrap {
			if n.Data == "msup" || n.Data == "msubsup" && i == 2 {
				b.WriteString("^")
			} else if n.Data != "mfrac" {
				b.WriteString("_")
			}
			b.WriteString("{")
		}
		mathText(b, c)
		if wrap {
			b.WriteString("}")
		}
		i++
	}
	if n.Data == "msqrt" {
		b.WriteString("}")
	}
}

func normalizeMath(n *html.Node) {
	if !dom.HasClass(n, "math") || n.FirstChild == nil || n.FirstChild != n.LastChild || n.FirstChild.Type != html.TextNode {
		return
	}
	tex := strings.TrimSpace(n.FirstChild.Data)
	inline := strings.HasPrefix(tex, `\(`) && strings.HasSuffix(tex, `\)`)
	block := strings.HasPrefix(tex, `\[`) && strings.HasSuffix(tex, `\]`)
	if inline || block {
		n.Data, n.DataAtom = "math", atom.Math
		n.Attr = []html.Attribute{{Key: "alttext", Val: tex[2 : len(tex)-2]}}
		if block {
			n.Attr = append(n.Attr, html.Attribute{Key: "display", Val: "block"})
		}
	}
}
