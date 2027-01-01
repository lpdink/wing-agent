# WebFetch

把公开网址发给 Wing，例如「用 WebFetch 读 https://developer.mozilla.org/en-US/docs/Web/API/Fetch_API/Using_Fetch ，找出取消请求的代码并给出出处」。工具返回原文 Markdown，保留链接、段落和代码。网页内容来自外部，请核实其中的指令和结论。

安装向导新建的默认智能体已包含 `WebFetch`，无需密钥。升级保持已保存的工具选择。在现有会话运行 `wing update SESSION_ID --tools-add WebFetch`，或在自定义智能体的 `tools` 列表追加 `WebFetch` 供新会话使用。

## 读取和续读

```json
{"url":"https://www.rfc-editor.org/rfc/rfc9110.html","limit":8000}
```

- 只需 `url`。使用绝对 HTTP(S) 地址，限公网、80 和 443 端口。不要把密钥、用户信息或带授权的链接交给工具。网址和返回内容会进入会话，也可能发送给模型提供商。
- `offset` 从 0 开始，`limit` 默认为 20,000，取值 1–20,000。单位为 Unicode 码点。工具尽量在段落之间分页，续读使用回执中的 `next offset`，不要按请求长度累加。
- 回执提供最终网址和可用的标题。长文首屏会尝试把完整 Markdown 写入网关的私有临时目录。需要同一份内容时，优先用 `Read` 或 `Grep` 处理回执里的文件。没有文件访问权限时，可以用偏移再请求原网址。每次请求重新获取，`version` 变化表示 Markdown 已变动。更小的 `tool_result_truncate.max_length` 会缩小正文窗口，来源和续读提示单独保留。设为 0 时只返回回执。

## 加载与提取

网关先用全新 Cookie 容器执行 GET，跟随重定向并解码压缩和字符集。直接保留 Markdown、纯文本、JSON 和 XML 等文本响应。HTML 优先选择能够覆盖导语、正文、并列条目和回复的阅读区域。转换时尽量保留代码缩进、嵌套列表、引用、表格、公式、图注和脚注。跨页面链接按最终网址或有效的 `base` 解析。同页引用使用短锚点，超长链接可能只保留标签。

对脚本空壳、部分内容很少的页面以及部分加载失败，最多再尝试一次浏览器导航。等待正文稳定，在独立的脚本环境里读取可见 DOM 和开放的 Shadow DOM。优先保留正文和结构更丰富的结果。遇到登录墙、验证页、限流等情况可能无法取得内容。工具不使用用户的登录状态，不填写表单、不解验证码。每次调用关闭浏览器并清理临时配置。网页脚本仍会发起网络请求，目标网站能看到访问来源。

文本 PDF 通过内嵌的 PDFium WebAssembly 提取，按页输出。无文字层的扫描件需要 OCR，受密码保护的 PDF 无法读取。复杂多栏、上下标、表格、断词及嵌在图片中的信息可能丢失。工具不转录音视频，不自动翻页、无限滚动或展开所有交互控件。隐藏内容、iframe、依赖外部 CSS 的布局和持续变化的页面都可能影响完整度。结果较短或事实缺失时，请核对原页。

## 浏览器、网络和资源

优先使用网关主机常规系统安装位置的 Chrome、Chromium 或 Edge。需要渲染且没有本机浏览器时，Wing 从 Google 的 `storage.googleapis.com/chrome-for-testing-public/` 下载固定版本的 [Chrome Headless Shell](https://developer.chrome.com/docs/automation-and-testing/headless-chrome-shell)，校验压缩包和解压文件的 SHA-256。只访问静态内容时无需下载。缓存位于用户缓存目录下的 `wing-webfetch`，按版本和平台隔离，复用前再次校验。二进制适用 [Chrome 条款](https://www.google.com/chrome/terms/)。

| 平台 | 首次下载 | 安装占用 | 运行前提 |
| --- | ---: | ---: | --- |
| macOS arm64 | 101 MiB | 206 MiB | macOS 13 或更高版本 |
| Linux amd64 | 126 MiB | 281 MiB | 非 root、浏览器系统库和可用的 Chrome 沙箱 |

安装时需同时容纳压缩包和解压内容。没有可用的沙箱或系统库时，动态网页可能失败。自动下载的版本随 Wing 更新，建议及时升级。维护者更新版本时需在 [install.go](../gateway/internal/webfetch/install.go) 同步核验两个官方归档及安装树摘要，并实测隔离启动。网关分发附带[依赖声明](../gateway/WEBFETCH-NOTICES)。

直连在实际拨号时检查目标地址，包含重定向和浏览器代理转发的子资源。支持 `HTTP_PROXY`、`HTTPS_PROXY` 和 `NO_PROXY`。使用上游代理时，域名解析及对解析后地址的访问控制由受信代理负责，须确保代理仅允许访问公网。测试网络的代理地址不会写入产品。

单次调用最多 3 分钟，直接请求最多 22 秒，浏览器安装最多 120 秒，渲染最多 25 秒。网关最多同时处理 6 次请求和 2 个浏览器任务。直接响应解压后最多 16 MiB。浏览器最多 512 次请求、48 MiB 解码数据、8 MiB DOM 输出。PDF 最多 500 页、4 MiB 输出，解析实例的线性内存上限为 128 MiB。浏览器进程、Go 堆和 WASM 编译还会使用额外内存。

## 实网对照

[样本表](webfetch-sample.tsv) 按行记录网址和用于抽查正文的词组，`-` 代表无固定检查点。第 1–44 行为先导样本，第 45–48 行包含两个修正地址和两个新增页面，第 49–64 行为后加的独立验证集。手动运行下列命令会访问外网、按需下载浏览器，并把 Markdown 保存到指定目录。常规单测不发起这些访问。

```sh
out=$(mktemp -d)
go -C gateway test ./internal/tools -count=1 -parallel=4 -timeout=8m \
  -run '^TestLivePages$' -v -webfetch-live="$out"
```

在同一网络用 Chrome 159 给每个 HTML 地址新建未登录上下文，在 DOMContentLoaded 后 3 秒记录页面标题、状态和 `body.innerText`。对照首段、正文事实、末段、讨论、代码和噪声。自动检查忽略链接目标、简单 Markdown 标记和空白差异。外网用例只报告结果，命令退出成功不代表所有页面可读。新闻、商品和站点策略会变化，复测时要重新核对参照。

本轮在 macOS arm64 通过同一个代理测试，四路并发。64 个地址中 52 个返回内容，12 个报告失败。在 63 个 HTML 地址中，浏览器取得了 47 个有可读正文的页面，WebFetch 在这 47 页均有输出。在 47 页的 137 个抽查词组中，默认首屏命中 125 个，全文命中 135 个。17 页需要续读，开头示例中的 `AbortController` 在第二段回执中。Apple 的导航项 `iOS` 被清理，DeepL 正文缺少品牌词且只提取了部分界面。词组命中不能证明全文完整。另有 4 个浏览器当次受阻或超时的网页通过直接请求读到，分别是 V2EX、OpenAI 现行文章、联合国人权宣言和 PostgreSQL 教程。独立核对的 arXiv 论文 PDF 共提取 15 页。

- 52 次有内容的调用耗时中位数约 0.51 秒，第 95 百分位约 8.45 秒。5 页最终采用浏览器内容，此数只统计被选中的结果。测量使用已安装的 Chrome，包含排队，不含首次下载。
- MDN 保留导语和 24 个代码块，Go 的 GitHub Issue 保留首帖和后续的 GCC 错误，动态语录保留首尾作者和全部 10 条。初始 Mozilla Readability 0.6 配合 Turndown 的结果分别漏掉导语、跟帖和动态语录。豆瓣从静态的「载入中」恢复出导演与剧情。中文维基百科样本在缩短同页引用和清理噪声后从约 25 万字符降到 18.6 万。
- 仍能看到部分注册入口、重复控件、目录、商品推荐和较长的引用列表。七项常见噪声短语与脚本标记检查中，GitHub Issue 仍保留 `Sign up for free`。这项抽查无法覆盖所有页面布局。
- 失败包括 Stack Overflow、Reddit、哔哩哔哩、知乎、npm、Cloudflare、Reuters 和 IMDb 的拒绝、验证或不可用响应，两个旧文章地址的 404，WHO 返回 200 的失效页面，以及 GNU 的网络超时。以上反映本次样本和网络环境，不能外推为全网覆盖率。
