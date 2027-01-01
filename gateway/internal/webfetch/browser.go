package webfetch

import (
	"context"
	"errors"
	"fmt"
	"net/netip"
	"net/url"
	"os"
	"path/filepath"
	"sync/atomic"
	"time"

	"github.com/chromedp/cdproto/browser"
	"github.com/chromedp/cdproto/cdp"
	"github.com/chromedp/cdproto/network"
	cdpage "github.com/chromedp/cdproto/page"
	"github.com/chromedp/cdproto/runtime"
	"github.com/chromedp/cdproto/target"
	"github.com/chromedp/chromedp"
)

func render(ctx context.Context, executable, proxyURL, rawURL string) (html string, finalURL string, err error) {
	proxy, err := url.Parse(proxyURL)
	if err != nil || proxy.Scheme != "http" || proxy.User != nil {
		return "", "", errors.New("browser requires an HTTP proxy")
	}
	addr, err := netip.ParseAddrPort(proxy.Host)
	if err != nil || !addr.Addr().IsLoopback() || addr.Port() == 0 {
		return "", "", errors.New("browser requires a loopback proxy address")
	}
	if !filepath.IsAbs(executable) || !browserWebURL(rawURL) {
		return "", "", errors.New("browser requires an absolute executable path and HTTP(S) URL")
	}
	home, err := os.MkdirTemp("", "wing-browser-")
	if err != nil {
		return "", "", err
	}
	defer os.RemoveAll(home)
	ctx, cancel := context.WithTimeout(ctx, 25*time.Second)
	defer cancel()
	ctx, abort := context.WithCancelCause(ctx)
	defer abort(nil)

	// The allocator owns a fresh profile and a private debugging pipe. Override
	// its root default: fail startup if Chrome cannot run sandboxed.
	alloc, release := chromedp.NewExecAllocator(ctx,
		chromedp.ExecPath(executable), chromedp.NoInheritEnv,
		chromedp.Env("HOME="+home, "TMPDIR="+home, "USERPROFILE="+home, "LOCALAPPDATA="+home, "TEMP="+home, "TMP="+home),
		chromedp.Headless, chromedp.NoFirstRun, chromedp.NoDefaultBrowserCheck, chromedp.WindowSize(1366, 900),
		chromedp.Flag("no-sandbox", false), chromedp.Flag("enable-automation", true),
		chromedp.Flag("disable-background-networking", true), chromedp.Flag("disable-component-update", true),
		chromedp.Flag("disable-extensions", true), chromedp.Flag("disable-sync", true),
		chromedp.Flag("password-store", "basic"), chromedp.Flag("use-mock-keychain", true),
		chromedp.ProxyServer("http://"+addr.String()), chromedp.Flag("proxy-bypass-list", "<-loopback>"),
		chromedp.Flag("host-resolver-rules", "MAP * ~NOTFOUND, EXCLUDE "+addr.Addr().String()),
		chromedp.Flag("disable-quic", true), chromedp.Flag("disable-breakpad", true),
		chromedp.Flag("disable-dev-shm-usage", true),
		chromedp.Flag("force-webrtc-ip-handling-policy", "disable_non_proxied_udp"),
		chromedp.Flag("webrtc-ip-handling-policy", "disable_non_proxied_udp"),
	)
	defer release()
	budget := &browserBudget{abort: abort}
	tab, closeTab := chromedp.NewContext(alloc, chromedp.WithChildTargets(budget.watchChild))
	defer closeTab()
	result, err := budget.navigate(tab, rawURL)
	if cause := context.Cause(ctx); cause != nil {
		return "", "", cause
	}
	if err != nil {
		return "", "", err
	}
	if !browserWebURL(result.URL) || result.HTML == "" || len(result.HTML) > 8<<20 {
		return "", "", errors.New("invalid or oversized rendered HTML")
	}
	return result.HTML, result.URL, nil
}

func browserWebURL(raw string) bool {
	u, err := url.Parse(raw)
	return err == nil && (u.Scheme == "http" || u.Scheme == "https") && u.Hostname() != "" && u.User == nil
}

type browserBudget struct {
	abort           context.CancelCauseFunc
	requests, bytes atomic.Int64
}

func (b *browserBudget) count(requests, bytes int64) {
	if b.requests.Add(requests) > 512 || b.bytes.Add(bytes) > 48<<20 {
		b.abort(errors.New("browser request or decoded byte limit exceeded"))
	}
}

// Out-of-process frames and workers have independent Network event streams.
func (b *browserBudget) watchChild(ctx context.Context, t *chromedp.Target, _ *target.Info) error {
	requests := cdp.Events(ctx, t, network.RequestWillBeSent)
	data := cdp.Events(ctx, t, network.DataReceived)
	go func() {
		for _, err := range requests {
			if err != nil {
				return
			}
			b.count(1, 0)
		}
	}()
	go func() {
		for event, err := range data {
			if err != nil {
				return
			}
			b.count(0, event.DataLength)
		}
	}()
	_, err := cdp.Call(ctx, t, network.Enable, network.EnableParams{})
	return err
}

// Chrome variants have shipped different WebRTC policy switches. Check
// the effective policy on about:blank before opening the requested site.
const checkRTC = `(async () => {
  if (typeof RTCPeerConnection === 'undefined') return true;
  const peer = new RTCPeerConnection({iceServers: []});
  try {
    const done = new Promise(resolve => {
      peer.onicecandidate = e => resolve(e.candidate === null);
      setTimeout(() => resolve(false), 1500);
    });
    peer.createDataChannel('check');
    await peer.setLocalDescription(await peer.createOffer());
    return await done;
  } finally { peer.close(); }
})()`

type browserSnapshot struct{ HTML, URL string }

func (b *browserBudget) navigate(ctx context.Context, rawURL string) (browserSnapshot, error) {
	var empty browserSnapshot
	deny := browser.SetDownloadBehaviorParams{Behavior: browser.SetDownloadBehaviorBehaviorDeny}
	if _, err := chromedp.CallBrowser(ctx, browser.SetDownloadBehavior, deny); err != nil {
		return empty, err
	}
	safe, err := chromedp.Run(ctx, chromedp.Evaluate[bool](checkRTC, chromedp.EvalAwaitPromise))
	if err != nil {
		return empty, err
	}
	if !safe {
		return empty, errors.New("browser could not confirm WebRTC isolation")
	}
	tree, err := chromedp.Call(ctx, cdpage.GetFrameTree, cdp.Empty{})
	if err != nil {
		return empty, err
	}
	main := tree.FrameTree.Frame.ID
	var doc network.RequestID
	var loader cdp.LoaderID
	const maxNavigations = 10
	var navigations atomic.Int64
	ready := make(chan int64, maxNavigations)
	// Match the final main document. Neither an iframe nor an old document
	// should decide the status of a client-side redirect.
	err = chromedp.Listen(ctx, func(event any) {
		switch e := event.(type) {
		case *network.EventRequestWillBeSent:
			b.count(1, 0)
			if e.FrameID == main && e.Type == network.ResourceTypeDocument {
				if navigations.Add(1) > maxNavigations || !browserWebURL(e.Request.URL) {
					b.abort(errors.New("invalid or excessive browser navigation"))
					return
				}
				doc, loader = e.RequestID, ""
			}
		case *network.EventDataReceived:
			b.count(0, e.DataLength)
		case *network.EventLoadingFailed:
			if e.RequestID == doc {
				b.abort(fmt.Errorf("browser navigation failed: %s", e.ErrorText))
			}
		case *network.EventResponseReceived:
			if e.RequestID == doc {
				if status := e.Response.Status; status < 200 || status >= 300 || status == 204 || status == 205 || status == 206 {
					b.abort(fmt.Errorf("browser HTTP status %d", status))
				}
				if mime := e.Response.MimeType; mime != "text/html" && mime != "application/xhtml+xml" {
					b.abort(fmt.Errorf("browser expected HTML, got %s", mime))
				}
				loader = e.LoaderID
			}
		case *cdpage.EventLifecycleEvent:
			if e.FrameID == main && loader != "" && e.LoaderID == loader && e.Name == "DOMContentLoaded" {
				ready <- navigations.Load()
				loader = ""
			}
		}
	})
	if err != nil {
		return empty, err
	}
	nav, err := chromedp.Call(ctx, cdpage.Navigate, cdpage.NavigateParams{URL: rawURL})
	if err != nil {
		return empty, err
	}
	if nav.ErrorText != "" || nav.IsDownload {
		return empty, fmt.Errorf("browser could not open document: %s", nav.ErrorText)
	}
	for {
		select {
		case <-ctx.Done():
			return empty, ctx.Err()
		case n := <-ready:
			if n != navigations.Load() {
				continue
			}
			world, err := chromedp.Call(ctx, cdpage.CreateIsolatedWorld, cdpage.CreateIsolatedWorldParams{FrameID: main})
			var result browserSnapshot
			if err == nil {
				result, err = chromedp.Run(ctx, chromedp.Evaluate[browserSnapshot](snapshotScript, chromedp.EvalAwaitPromise,
					func(p *runtime.EvaluateParams) { p.ContextID = world.ExecutionContextID }))
			}
			if n == navigations.Load() {
				return result, err
			}
		}
	}
}

// Run in a separate JS world so page scripts cannot replace DOM APIs. Build
// the composed tree in an inert document, without executing custom elements.
const snapshotScript = `(async () => {
  const pause = () => new Promise(resolve => setTimeout(resolve, 250));
  const keepAttribute = /^(id|class|role|lang|dir|title|alt|href|src|datetime|start|colspan|rowspan|scope|aria-label|aria-hidden|itemprop|rel|open)$/;
  const start = performance.now();
  let last = '', changed = start;
  for (;;) {
    const out = document.implementation.createHTMLDocument(document.title.slice(0, 4096));
    const base = document.querySelector('base[href]');
    if (base && base.href.length <= 8192) {
      const link = out.createElement('base');
      link.href = base.href;
      out.head.append(link);
    }
    let nodes = 0, size = 0;
    function copy(node, parent, depth, visible) {
      if (++nodes > 150000 || depth > 512 || size > 8*1024*1024) throw Error('rendered DOM limit exceeded');
      if (node.nodeType === Node.TEXT_NODE) {
        if (visible) {
          size += node.length;
          if (size > 8*1024*1024) throw Error('rendered text limit exceeded');
          parent.append(node.data);
        }
        return;
      }
      if (node.nodeType !== Node.ELEMENT_NODE ||
          node.matches('script,style,noscript,template,link,meta,iframe,object,embed,canvas,input,textarea')) return;
      const css = getComputedStyle(node);
      if (css.display === 'none' || css.opacity === '0' || css.contentVisibility === 'hidden') return;
      const el = out.importNode(node, false);
      const shown = css.visibility === 'visible';
      for (const attr of Array.from(el.attributes)) {
        if (!shown || attr.value.length > 8192 || !keepAttribute.test(attr.name)) el.removeAttribute(attr.name);
        else size += attr.value.length;
      }
      // MathML annotations hold the author's source, even when only the
      // presentation tree is painted. Copy just TeX for visible formulas.
      if (shown && node.localName === 'math') {
        const tex = node.querySelector('annotation[encoding="application/x-tex" i],annotation[encoding="application/tex" i]')?.textContent || node.getAttribute('alttext');
        if (tex && tex.length <= 8192) { el.setAttribute('alttext', tex); size += tex.length; }
        if (node.getAttribute('display') === 'block') el.setAttribute('display', 'block');
      }
      parent.append(el);
      let children = (node.shadowRoot || node).childNodes;
      if (node instanceof HTMLSlotElement) children = node.assignedNodes({flatten:true});
      if (node instanceof HTMLDetailsElement && !node.open) children = node.querySelectorAll(':scope > summary:first-of-type');
      for (const child of children) copy(child, el, depth+1, shown);
    }
    out.body.remove();
    if (document.body) copy(document.body, out.documentElement, 0, true);
    const text = out.body?.textContent.trim() || '';
    const now = performance.now(), elapsed = now - start;
    if (text !== last) { last = text; changed = now; }
    const pending = !text || text === out.querySelector('h1')?.textContent.trim() ||
                    /^(loading|please wait|加载中|正在加载)[\s.…!]*$/i.test(text);
    const substantial = text.length >= 350 || out.querySelector('pre code')?.textContent.trim();
    const stable = now-changed >= 900 && elapsed >= (substantial ? 1500 : 3200);
    if (elapsed >= 6000 || (!pending && document.readyState === 'complete' && stable)) {
      if (pending) throw Error('no visible browser content');
      const html = out.documentElement.outerHTML;
      if (html.length > 8*1024*1024 || new Blob([html]).size > 8*1024*1024) throw Error('rendered HTML limit exceeded');
      return {html, url: location.href};
    }
    await pause();
  }
})()`
