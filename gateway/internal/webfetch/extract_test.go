package webfetch

import (
	"errors"
	"net/url"
	"strconv"
	"strings"
	"testing"
)

func TestExtract(t *testing.T) {
	base, err := url.Parse("https://example.org/docs/api/index.html?old=1")
	if err != nil {
		t.Fatal(err)
	}
	tests := []struct {
		name, html, title string
		want, omit        []string
	}{
		{"guide", `<title>  A &amp; B
 Guide </title><header>site</header><main><h1>API</h1><p>Intro</p><nav>menu</nav>
 <article><h2 id="fetch"><a href="#fetch">Fetch</a></h2><p>See <code>fetch()</code>.</p>
 <aside>Important note</aside><blockquote>quoted</blockquote><footer>By Jo <time>2026</time></footer></article>
 <section><h2>Appendix</h2><ol><li>Reference</li></ol></section></main><footer>copyright</footer>`,
			"A & B Guide", []string{"# API", "Intro", "## Fetch", "`fetch()`", "Important note", "> quoted", "By Jo 2026", "## Appendix", "1. Reference"},
			[]string{"site", "menu", "copyright", "#fetch"}},
		{"discussion", `<h1>Question</h1><article><p>First post</p></article>
<ol><li><article><strong>Lee</strong><p>Reply</p><pre>failed to interpret gcc output</pre></article></li>
<li><article>Alex: solved</article></li></ol>`,
			"Question", []string{"# Question", "First post", "**Lee**", "Reply", "failed to interpret gcc output", "Alex: solved"}, nil},
		{"siblings", `<div id="Main"><div><a href="1">First</a></div>
<div><a href="2">Second</a></div>
<div><a href="3">Last</a></div></div>`,
			"", []string{"[First](https://example.org/docs/api/1)", "[Second]", "[Last]"}, nil},
		{"code", "<main><button>Copy</button><pre class='brush: js'><code>" +
			"  <span>const x</span> = `a```b`;\n\n\n\treturn x &lt; 3;\n</code></pre><p>Use <code>a`b</code>.</p></main>", "", []string{"````js\n  const x = `a```b`;\n\n\n\treturn x < 3;\n````", "``a`b``"},
			[]string{"Copy"}},
		{"lists and tables", `<ol start=3><li>outer<ul><li>inside</li></ul></li><li>end</li></ol>
 <table><caption>Prices</caption>
<tr><th>Item</th><th>Value</th></tr>
<tr><td rowspan=2>A|B</td><td>1<br>2</td></tr>
<tr><td>3</td></tr></table>`,
			"", []string{"3. outer", "   - inside", "4. end", "Prices", "| Item | Value |", "|---|---|", `| A\|B | 1<br />2 |`, "|  | 3 |"}, nil},
		{"base", `<base href="../guide/"><base href="https://wrong.example/"><main>参见<a href="./read(x)?a=1&amp;b=2#notes">正文</a>，和<a href="#fn1">注释</a>。
<figure><img data-src="//img.example.org/a b.jpg" src="data:image/png,hidden" alt="示例"><figcaption>图 1</figcaption></figure></main>`,
			"", []string{"参见[正文](https://example.org/docs/guide/read%28x%29?a=1&b=2#notes)，和[注释](https://example.org/docs/guide/#fn1)。", "![示例](https://img.example.org/a%20b.jpg)", "图 1"},
			[]string{"wrong", "data:"}},
		{"filter", `<base href="javascript:no"><script>secret</script>
<style>secret</style><noscript>secret</noscript><template>secret</template>
<div aria-hidden="true">secret</div><span hidden>secret</span>
<span style="color:red; DISPLAY: none!important">secret</span>
<div class="cookie-banner">secret</div><div role="dialog">secret</div>
<button role="tab" aria-selected="false" aria-controls="inactive">secret</button>
<div role="tabpanel" id="inactive">secret</div>
<a href="javascript:secret()">label</a> <a href="https://user:secret@a.test/">auth</a>
<img srcset="data:secret" src="data:image/png;base64,secret" alt="diagram"><a href="../ok">next</a>`,
			"", []string{"label", "auth", "diagram", "[next](https://example.org/docs/ok)"},
			[]string{"secret", "data:", "javascript:"}},
		{"math", `<p>求<span class="katex"><span class="katex-mathml"><math><semantics>
<mi>duplicate</mi><annotation encoding="application/x-tex">x_i^2 + \alpha</annotation>
</semantics></math></span><span class="katex-html" aria-hidden="true">duplicate</span></span>。</p>
 <math display="block"><mfrac><msup><mi>x</mi><mn>2</mn></msup><msqrt><mi>y</mi></msqrt></mfrac></math><span class="math inline">\(a_b\)</span>`,
			"", []string{`求$x_i^2 + \alpha$。`, "$$\n\\frac{x^{2}}{\\sqrt{y}}\n$$", `$a_b$`},
			[]string{"duplicate"}},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()
			doc, err := extract(tt.html, base)
			title, md := doc.Title, doc.Markdown
			if err != nil || title != tt.title {
				t.Fatalf("title %q, err %v", title, err)
			}
			rest := md
			for _, s := range tt.want {
				_, after, ok := strings.Cut(rest, s)
				if !ok {
					t.Fatalf("missing or out of order %q in %q", s, md)
				}
				rest = after
			}
			for _, s := range tt.omit {
				if strings.Contains(md, s) {
					t.Errorf("unexpected %q in %q", s, md)
				}
			}
		})
	}
}

func TestExtractLimits(t *testing.T) {
	var attrs strings.Builder
	for i := range 520 {
		attrs.WriteString(" a" + strconv.Itoa(i))
	}
	for _, source := range []string{
		"<div" + attrs.String() + ">",
		strings.Repeat("<div>", 150),
		strings.Repeat("<br>", 125000),
		strings.Repeat("<br>", 260000),
	} {
		if _, err := extract(source, nil); !errors.Is(err, errDOMLimit) {
			t.Fatalf("size %d: %v", len(source), err)
		}
	}
}

func TestExtractOutsideLandmark(t *testing.T) {
	for _, html := range []string{
		`<main><article>Long question with a short answer</article></main><div id="replies">yes</div>`,
		`<article>Long question with a short answer</article><div class="comment">yes</div>`,
		`<main>Long question with a short answer</main><footer role="contentinfo"><ol class="footnotes"><li>yes</li></ol></footer>`,
	} {
		doc, err := extract(html, nil)
		md := doc.Markdown
		if err != nil || !strings.HasPrefix(md, "Long question") || !strings.HasSuffix(md, "yes") || strings.Count(md, "yes") != 1 {
			t.Fatalf("%q, %v", md, err)
		}
	}
}

func TestExtractMalformed(t *testing.T) {
	doc, err := extract(`<main><p>one<p>two<details><summary>three</summary>secret</details><table><tr><td colspan="9999999999999999">four`, nil)
	md := doc.Markdown
	if err != nil || !strings.Contains(md, "one\n\ntwo") || !strings.Contains(md, "three") || strings.Contains(md, "secret") || !strings.Contains(md, "four") {
		t.Fatalf("%q, %v", md, err)
	}
}

func TestReadingNoiseAndStructure(t *testing.T) {
	source := `<div>nav</div><div id="content"><h1>Doc</h1>
 <div class="example_code">one<br>
 <span>two</span></div><div id="related">more news</div>
 <img alt="" src="empty.jpg"><img src="avatar.jpg" class="avatar">
 <a href="#fn">Source</a><a href="bad%0">invalid</a>
 <a href="/out?` + strings.Repeat("a", 600) + `">Long link</a>
 <table><tr><td><div>layout</div></td></tr></table>
 <table><tr><th>Item</th><th>Price</th></tr><tr><td>A</td><td>5</td></tr></table>
 <span class="katex-display"><math><msub> <mi>x</mi> <mn>2</mn> </msub><annotation>noise</annotation></math></span>
 <span class="math">\[E=mc^2\]</span>
 <aside class="footnotes"><p id="fn">Footnote</p></aside></div>`
	doc, err := extract(source, articleURL)
	md := doc.Markdown
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{"Doc", "one", "two", "[Source](#fn)", "invalid", "Long link", "layout", "| Item | Price |", "x_{2}", "E=mc^2", "Footnote"} {
		if !strings.Contains(md, want) {
			t.Errorf("missing %q: %s", want, md)
		}
	}
	for _, bad := range []string{"more news", "empty.jpg", "avatar.jpg", "noise", "aaaa", "nav"} {
		if strings.Contains(md, bad) {
			t.Errorf("unexpected %q: %s", bad, md)
		}
	}
}

func TestLeadAndArticleSelection(t *testing.T) {
	for _, tc := range []struct{ source, want string }{
		{`<aside>subscribe</aside><article><h1>Title</h1><p>The only article on this page.</p></article>`, "# Title\n\nThe only article on this page."},
		{"<h1>Heading</h1>\n  <p>Intro</p>\n<main>Text</main>", "# Heading\n\nIntro\n\nText"},
		{`<h1>Site</h1><aside>Unrelated</aside><main>Text</main>`, "Text"},
		{`<main class="footnotes"><p>Notes</p></main>`, "Notes"},
	} {
		doc, err := extract(tc.source, articleURL)
		md := doc.Markdown
		if err != nil || strings.TrimSpace(md) != tc.want {
			t.Errorf("%s: %q, %v", tc.source, md, err)
		}
	}
}
