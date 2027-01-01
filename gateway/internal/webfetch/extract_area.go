package webfetch

import (
	"strings"

	"github.com/JohannesKaufmann/dom"
	"golang.org/x/net/html"
	"golang.org/x/net/html/atom"
)

type readingRegion struct {
	node     *html.Node
	score    int
	headings int
	replies  int
}

// Prefer the broad landmark. A single post is a safe choice only when it
// accounts for most of the prose and leaves no other page heading behind.
func readingArea(body *html.Node) *html.Node {
	var main, content, article readingRegion
	var articles, mains int
	var measure func(*html.Node) readingRegion
	measure = func(n *html.Node) readingRegion {
		if n.Type == html.TextNode {
			return readingRegion{score: len(strings.TrimSpace(n.Data))}
		}
		r := readingRegion{node: n}
		for c := range n.ChildNodes() {
			child := measure(c)
			r.score += child.score
			r.headings += child.headings
			r.replies += child.replies
		}
		switch n.DataAtom {
		case atom.A:
			r.score = (r.score + 3) / 4
		case atom.P, atom.Pre:
			r.score += min(100, r.score)
		case atom.H1:
			if n.FirstChild == nil || n.FirstChild.DataAtom != atom.A || htmlAttr(n.FirstChild, "href") == "" {
				r.headings++
			}
		}
		id := strings.ToLower(htmlAttr(n, "id"))
		if id == "comments" || id == "replies" || dom.HasClass(n, "reply") || dom.HasClass(n, "comment") {
			r.replies++
		}
		switch {
		case n.DataAtom == atom.Main || htmlAttr(n, "role") == "main":
			main = r
			mains++
		case n.DataAtom == atom.Article || htmlAttr(n, "role") == "article" || dom.HasClass(n, "article"):
			article = r
			articles++
		case id == "main" || id == "content" || id == "main-content" || strings.HasPrefix(htmlAttr(n, "class"), "mainContent_"):
			if r.score > content.score {
				content = r
			}
		}
		return r
	}
	all := measure(body)
	if mains == 1 && main.score > 0 && main.replies == all.replies {
		if main.headings == 0 && all.headings == 1 {
			includeLead(main.node)
		}
		return main.node
	}
	if articles == 1 && article.score > 0 && article.score*3 >= all.score*2 &&
		article.headings == all.headings && article.replies == all.replies {
		return article.node
	}
	if content.score > 0 && content.score*2 >= all.score &&
		content.headings == all.headings && content.replies == all.replies {
		return content.node
	}
	return body
}

func isNotes(n *html.Node) bool {
	return htmlAttr(n, "role") == "doc-endnotes" || htmlAttr(n, "id") == "footnotes" || dom.HasClass(n, "footnotes")
}

// Some publishers place the referenced notes after the main landmark.
func includeNotes(body, root *html.Node) {
	if root == body {
		return
	}
	for _, n := range dom.FindAllNodes(body, isNotes) {
		if n == root {
			continue
		}
		inside := false
		for a := range n.Ancestors() {
			if a == root || isNotes(a) {
				inside = true
				break
			}
		}
		if !inside && !dom.ContainsNode(n, func(c *html.Node) bool { return c == root }) {
			dom.RemoveNode(n)
			root.AppendChild(n)
		}
	}
}

// Documents sometimes put the title and lead just before the main landmark.
func includeLead(main *html.Node) {
	var lead []*html.Node
	for n := main.PrevSibling; n != nil; n = n.PrevSibling {
		if n.Type == html.TextNode && strings.TrimSpace(n.Data) == "" {
			continue
		}
		if n.DataAtom != atom.P && n.DataAtom != atom.H1 {
			return
		}
		lead = append(lead, n)
		if n.DataAtom == atom.H1 {
			for _, item := range lead {
				dom.RemoveNode(item)
				main.InsertBefore(item, main.FirstChild)
			}
			return
		}
	}
}
