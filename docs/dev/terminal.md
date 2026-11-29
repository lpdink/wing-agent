# Web 终端（决策与协议）

> 本文只冻结**决策与协议**。实现细节（命名、内部结构、错误文案）由实现者判断；
> 若本文与代码现状冲突，以现状为准，并在文末「实现记录」里写明。

## 0. 一句话

网关自己持有 PTY，浏览器用 xterm.js 通过**一条二进制 WS 直通字节**；4 个 HTTP 端点管生命周期。
**不做持久化**：网关重启 = 所有终端被杀，这是明确的产品语义，不是缺陷。

## 1. 非目标（本次不做，别偷偷做）

tmux / 任何 multiplexer 后端、落盘与恢复、多观察者 fan-out、一次性票据、
字体打包、主题精调、图片协议（kitty/iTerm2）、移动端布局、ack 流控窗口、
Windows/ConPTY、把终端内容喂给 agent。

## 2. 资源与语义

`Terminal`（仅内存，进程内字典）：

| 字段 | 说明 |
|---|---|
| `id` | `t-` + 8 位 hex；所有入参先过格式校验（只许 `[a-z0-9-]`） |
| `title` | 缺省取 shell basename，可被 OSC 0/2 更新（可选） |
| `cwd` / `shell` / `pid` | 创建事实 |
| `cols` / `rows` | 最近一次已知尺寸 |
| `created_at` | ISO |
| `alive` / `exit` | `exit: {code, signal}`，进程结束后保留条目直到 close |

- **单 viewer**：一个 terminal 同时只允许一条 WS。新 attach 关闭旧连接（close code 4009, `superseded`）。
  不做 fan-out，不做 ro/rw。
- **生命周期**：`create` → attach/detach（多次）→ 进程退出 → `close`（幂等）。
  进程退出后条目保留，`list` 仍可见（带 `exit`），直到显式 close 或被上限挤出。
- **上限**：最多 8 个终端；超限时拒绝 `create`（409），不自动淘汰。
- **网关退出**：显式 kill 所有 PTY（SIGTERM 进程组 → 1s → SIGKILL）。
  同时 PTY 本身也提供兜底语义：master fd 一关，内核给前台进程组发 SIGHUP。
- **鉴权**：与 `/ws`、`/api/session/*` 完全一致——同一个 `AuthMiddleware`、
  同一个 `extract_key_from_ws`（浏览器用 `?api_key=` 兜底）。不新造 ticket。
- **Origin**：只做一条最简校验（5 行）——请求带 `Origin` 时，只放行
  loopback（`localhost` / `127.0.0.1` / `::1`，任意端口，照顾 vite dev 的跨端口）
  或**与本次请求同 host:port** 的来源（scheme 取 Origin 自己的，http/https 默认端口
  各自对齐，所以反代在 8080 上终止 TLS、或在 443 上转发明文都成立）；否则拒绝握手。
  不引入配置项。**这条不能省**：CORS 管不到 WS，本机任意网页都能连过来。
  判据用 `Host` 头——它由浏览器按连接目标填写，跨站页面无法伪造。

### 进程与环境

- shell：`$SHELL` 优先，缺省 `/bin/zsh`；启动参数 **`-l -i`**（登录 + 交互，
  这样 `.zprofile` / `.zshrc` / oh-my-zsh / p10k 全都照常加载）。
- env：继承网关进程环境，额外注入
  - `TERM=xterm-256color`、`COLORTERM=truecolor`（不要用 `screen-*`）
  - `LANG` / `LC_ALL`：网关环境缺失时显式兜底 `en_US.UTF-8`（launchd 拉起的进程常常没有）
  - `WING_SESSION_ID`：`create` 传了 `session_id` 才注入（用户在终端里跑 `wing` 会成为该会话的**子会话**，这是血缘设计，不是 attach）
- cwd：`create.cwd` > 该 session 的 workspace > `$HOME`；不存在则 400。

## 3. HTTP（OpenAPI，按现有路由风格给 `response_model` / `tags=["terminal"]`）

```
GET  /api/terminal/list              → {terminals: Terminal[]}
POST /api/terminal/create            → {terminal: Terminal}
POST /api/terminal/close             → {ok: true, closed: bool}   # 幂等
WS   /ws/term?id=&cols=&rows=
```

`POST /api/terminal/create`：

```json
{"cwd": "/work/repo", "cols": 120, "rows": 30, "session_id": "20261129-…", "shell": null}
```

`cols/rows` 必填（1..500），缺失或越界 400——尺寸由前端算，网关不猜。

## 4. WS `/ws/term`

握手参数：`id`（必填）、`cols` / `rows`（必填，来自 fit()）。
错误：未知 id → close `4004`；尺寸非法 `4008`；Origin 拒绝 `4003`；被顶掉 `4009`。

**数据面零信封**：

- **binary** = 原始终端字节，双向直通。不做 base64、不切包、不加序号。
- **text** = JSON 控制帧。

服务端 → 客户端，顺序固定：`attached` → 回放字节 → 实时字节。

```json
{"type":"attached","id":"t-1a2b3c4d","cols":120,"rows":30,"pid":4321,"replayed":true}
{"type":"exit","code":0,"signal":null}
```

`replayed` = 历史是否被截断过（缓冲溢出）。客户端收到 `attached` 先 `term.reset()`，再写后续字节。

客户端 → 服务端：

```json
{"type":"resize","cols":120,"rows":30}
```

attach 后立刻发一次 `resize` 对齐尺寸；`fit()` 之后再发。

**重连语义**：同一 id 重新发起 WS，就是「再看一眼这个终端」——回放 + 继续直播。
POC 客户端不自动重连（刷新页面重连即可），SDK 里留好接缝。

## 5. 后端实现要点

布局照抄 `gateway/workspace/`（`__init__.py` 导出 router + `service.py` + `routes.py`）：

```
libs/core/wing/gateway/terminal/
  __init__.py     # terminal_router
  pty.py          # spawn / read / write / resize / kill
  history.py      # 上限缓冲 + 回放字节
  service.py      # 注册表、上限、attach 抢占、退出收尾
  routes.py       # 4 个端点 + /ws/term
```

PTY 要点（踩坑清单，别自己发明）：

1. `pty.openpty()` → `asyncio.create_subprocess_exec(shell, "-l", "-i", stdin=slave, stdout=slave, stderr=slave, start_new_session=True)`；父进程立刻关掉 slave fd。
2. 读：`loop.add_reader(master, …)` + `os.read`。**macOS 上子进程退出后读 master 返回 `EIO`，按 EOF 处理**。
3. 写：`os.write(master, data)`，捕获 `EAGAIN`（POC 可直接丢/重试一次）。
4. resize：`fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))`。
5. 关闭：先关 master（内核发 SIGHUP），1s 后 `killpg` SIGTERM，再 1s SIGKILL；`waitpid` 收尸。
6. 若 `Ctrl-Z` / `fg` 报 “no job control”，说明没拿到控制终端：补一次 `preexec_fn` 里的 `ioctl(slave, TIOCSCTTY, 0)`。

历史缓冲（`history.py`）：

- 上限 **8MB / 5000 行**，内存 `bytearray`，溢出从头部裁到**行边界**，并跳过 UTF-8 续字节（`b & 0xC0 == 0x80`）以免从半个字符开始。
- 回放字节 = `b"\x1b[0m\x1b[2J\x1b[H"` + 尾部；发生截断时先插一行 `\x1b[2m—— 更早的历史已滚出 ——\x1b[0m`。
- 回放后**发一次同尺寸 resize**，逼 TUI 走 SIGWINCH 重绘（不发，刷新后 `wing` 界面是一片空白）。

并发与背压：POC 单 viewer，读任务直接 `await ws.send_bytes()`——不写队列，浏览器慢就自然停在 PTY 缓冲上（这就是背压）。不做 ack 窗口。

测试（`libs/core/tests/test_terminal_*.py`，真 PTY，Linux/macOS）：

- `printf` 的字节序、退出码
- `stty size` 随 resize 变化
- 回放：attach → 产生输出 → 再 attach，第二路能看到历史
- 抢占：第二路 attach 后第一路收到 4009
- 未知 id / 非法尺寸 / 超上限
- close 后 `list` 不再有它；进程组无残留（`ps` 校验）

## 6. 前端实现要点（`~/ws/wing-app`）

依赖：`@xterm/xterm`、`@xterm/addon-fit`、`@xterm/addon-unicode11`（宽字符/emoji）。
都是浏览器包，不碰 Node，符合 SDK 的 import 边界检查。

- `packages/sdk/src/terminal.ts`：`TerminalApi`（list/create/close）+ `TerminalSocket`
  （binary/text 分流、`attach` / `exit` 事件、不自动重连）。从 `index.ts` 导出。
  WS URL 复用现有 `wsUrlFromBaseUrl` / `wsUrlWithApiKey`（浏览器带不了 header）。
- `packages/ui/src/js/terminal.js` + `index.html` 底部抽屉 + `styles.css`：
  - `⌘J` / `Ctrl+J` 开合；高度可拖（持久化到 localStorage）；面板隐藏时**不要** resize 到 0。
  - 首次打开时 `create({session_id: 当前会话, cwd: 当前会话 workspace})`；关闭抽屉不杀进程。
  - `ResizeObserver` + `fit()` 防抖 60ms → 发 `{"type":"resize"}`。
  - 字体：POC 用系统等宽栈（不打包字体）；`document.fonts.ready` 之后再 `open()` + `fit()`，否则列数会算错。
  - 主题：从现有 CSS 变量取 8–10 个色值映射 `theme`，明暗切换时重设 `term.options.theme`。
  - 焦点：终端聚焦时全局快捷键让路（Esc 不中断 agent、⌘K 不搜会话）。做法：焦点进入时给 `document.body` 加标记，全局 handler 首行判断。
  - 死亡态：收到 `exit` 显示一行 `—— 进程已退出（code 0）——` 并禁用输入。
- Electron（一行）：`apps/electron/src/main.ts` 的 `setPermissionRequestHandler`
  放行 `clipboard-read` / `clipboard-sanitized-write`，否则网页能复制、壳里不能。

## 7. 验收

自动化：`pytest libs/core/tests -k terminal`、`npm run check`、`npm test` 全绿。

手动（就是「看到效果」）：

1. 抽屉里 `pwd` → 是当前会话的 workspace；`ls --color` 有颜色。
2. 拖窗口 → `stty size` 跟着变。
3. 刷新页面 → 提示符和之前的输出还在，能继续输入。
4. 在终端里跑 `wing`（TUI）→ 全屏正常、按键可用、`Ctrl-C` 能退；刷新后重绘正确。
5. 关掉终端进程（`exit`）→ UI 显示退出态；再点「新终端」还能开。
6. 重启网关 → `GET /api/terminal/list` 为空（这是预期语义）。
7. Electron 里同样跑一遍（复制粘贴、TUI、resize）。

## 8. 已知缺口（写在这里，本次不做）

一次性票据（key 目前走 `?api_key=`）、Origin 配置化、ack 流控、多观察者与只读模式、
落盘与跨重启恢复、tmux/其他 multiplexer 后端、字体子集、终端内容供 agent 读取、
图片协议、`terminal.backend` 配置项。

---

## 实现记录

### 实际跑过的命令与结果

使用 macOS arm64、Python 3.12.14、Node 22.23.5、系统 Chrome 和 Electron 34.5.8。

| 命令 | 结果 |
|---|---|
| `.venv/bin/pytest libs/core/tests -k terminal` | 11 通过，其中 8 个为新增终端测试。覆盖真实 PTY 字节、退出码与环境、尺寸、同尺寸 SIGWINCH、回放、抢占、鉴权与 Origin、容量、进程组回收和历史截断。 |
| `.venv/bin/pytest libs/core/tests -k 'terminal or layering or gateway_workspace or gateway_server_lifecycle or gateway_setup_mode'` | 152 通过，1 个既有工作区用例跳过。 |
| `.venv/bin/pytest libs/wing-probe/scenarios/test_terminal_gateway.py` | 1 通过。用真网关验证了跨 Origin 升级被拒、允许的 loopback 来源、活跃 WS 下的优雅重启、抗 HUP/TERM 的 shell 被清理、重启后列表为空。 |
| `.venv/bin/ruff check`、`.venv/bin/ruff format --check`、`.venv/bin/ty check`（终端代码、测试及网关接线范围）和 `.venv/bin/vulture libs/ .vulture_whitelist.py` | 通过。 |
| `npm run check` | SDK、渲染器和桌面壳类型检查通过。 |
| `npm test` | SDK 247 通过，渲染器 165 通过，含 import 边界检查。 |
| `npm run test:browser` | 27 通过，含生产 Web 构建与终端夹具。覆盖创建请求的会话和工作区、⌘J/Ctrl+J、Esc/⌘K 焦点、拖高和窗口宽度、隐藏时不发尺寸、刷新复用与回放、主题、退出禁用输入及新建。 |
| `npm run build -w @wing/desktop` | Electron 主进程编译通过。 |
| `caddy adapt --config apps/web/Caddyfile.example --adapter caddyfile` | 成功生成含 `/ws/term` 的代理路由。Caddy 提示示例中已有的 `basicauth` 指令已弃用。 |
| `git diff --check` | 两仓均通过。 |

实际运行 `.venv/bin/python "$SMOKE_DIR/run.py" chrome` 和 `.venv/bin/python "$SMOKE_DIR/run.py" electron`。临时 Playwright 脚本通过 Probe 启动隔离的真网关与假 Provider，用当前仓库的 `target/release/wing` 跑真实 TUI。两端均验证了 `pwd` 等于会话工作区、`ls --color=always` 输出 ANSI 颜色、拖动抽屉后 `stty size` 改变、刷新保留同一进程和历史并可继续输入、TUI 全屏输入和刷新重绘、退出后新建并显式关闭。Electron 另外验证了终端复制与粘贴事件、`navigator.clipboard.readText()` 权限。

### 与本文不一致的地方及原因

- 第 3 节线协议只列出 `list`、`create`、`close` 三个 HTTP 路径和 `/ws/term`。实现以这四个已定义的入口为准。
- 网关默认使用 uvloop，它在 `setsid()` 和标准流重定向前调用 `preexec_fn`。子进程在 `preexec_fn` 内直接用原始 slave fd 执行 `setsid()` 和 `TIOCSCTTY`，再由原 `create_subprocess_exec` 启动 `shell -l -i`。回放后在同尺寸 ioctl 外向前台进程组补发 SIGWINCH，因为同尺寸 ioctl 本身不会触发重绘。
- Origin 拒绝在 `accept` 前提交 ASGI `4003`。Uvicorn 按 WebSocket 握手机制在线上返回 HTTP 403，浏览器得不到私有关闭码。合法握手上的未知 ID、非法尺寸和抢占分别走 `4004`、`4008` 和 `4009`。普通 HTTP 校验使用现有 FastAPI 错误响应，`create` 的尺寸错误单独映射为 400。
- `close` 按第 5 节先关 master 并给 HUP 留最多 1 秒，再按需 TERM → 1 秒 → KILL。网关优雅退出按第 2 节在关 master 后立即 TERM → 1 秒 → KILL。交互 shell 的前台和后台 job 可以各有独立进程组，收尾按同一 Unix session 找进程组。达到八条时按第 2 节拒绝创建，已退出条目由显式 `close` 释放。
- 抽屉只在 `sessionStorage` 记当前标签页的终端 ID 和开合状态，高度记在 `localStorage`。刷新时先用 `list` 核对 ID，再向网关请求回放。PTY 和终端内容均驻留网关内存。当前 `wing` TUI 的退出手势是 500ms 内按两次 Ctrl+C，实测遵循现有行为。
- HTTPS 反代示例接入了 `/ws/term`。从非 loopback 的明文 HTTP 页面发起终端连接会命中冻结的 Origin 限制，原局域网明文演示配置适用范围见该限制。

### 未覆盖 / 留坑

- 本机运行的是 macOS。Linux 真 PTY 和 Linux Electron 仍待实机复核。Electron 剪贴板验证用了渲染器事件和读取权限调用。若要验原生快捷键，可在终端选中一段无敏感内容，用 ⌘C、⌘V（Linux 用 Ctrl+Shift+C、Ctrl+Shift+V）确认选区能复制且粘贴进入 shell，再用 Ctrl+C 清掉输入行。
- 重启验收走网关优雅停机。`kill -9` 会跳过显式收尾，只剩 master fd 关闭产生的内核挂断语义。脱离该 Unix session 的子进程由其自身生命周期管理。
- 慢客户端只使用 ASGI 发送的传输背压，实测覆盖正常浏览器连接。极慢连接上的抢占关闭帧延迟、持续大流量和触发 EAGAIN 的大段粘贴没有压力测试。超长无换行输出会按字节上限保留尾部并跳过 UTF-8 续字节。
- 抽屉恢复面向同一标签页。关标签页后 PTY 按 detach 语义继续运行，可用 `list` 和 `close` 管理。重启网关前创建的终端 ID 在服务端失效。
### 2026-11-29 线上首轮排障：两条修正

1. **反代路由**：部署侧 Caddyfile 的 `handle /ws` 是精确匹配，`/ws/term` 落到了
   `file_server` 兜底（返回 200 + index.html），浏览器 WS 因此以 1006 关闭，UI 只显示
   「终端连接已断开」。已改为 `@gateway_ws path /ws /ws/term` 并热加载。
2. **Origin 规则放宽到「同 host:port」**：原规则只认 loopback 的 http 和同 host 的
   https，而 LAN/VPN 入口是 `http://<lan-ip>:8080`，会被 403 拒掉。现在 scheme 取
   Origin 自己的、host:port 与 `Host` 头比对，`test_terminal_origin_same_host_any_scheme`
   钉住（同 host 放行、异 host / 异端口 4003）。
3. 顺手修了一处测试 brittleness：`test_terminal_bytes_exit_and_workspace` 直接断言
   下一帧是 `exit`，而濒死的 shell 可能再冲出一帧输出；改为跳过二进制帧取 exit
   （`_exit_status`）。

### 2026-11-29 网关守护化：`process_group(0)` 不是 `setsid`

**症状**：在网关托管的终端里执行 `wing restart`（或 `wing stop && wing start`），网关确实被关掉，
但**永远不会再起来**；把一个从终端里 `wing start` 的网关连同终端窗口一起关掉，网关也跟着没了。

**根因**：`start.rs` 从开源首提交起就写着「新 session，避免终端关闭时被 SIGHUP 带走」，
但用的是 `process_group(0)`（只建新**进程组**，仍留在调用者的 session 里，仍带着那个控制终端）。
于是：① 网关收尾拆 PTY 时，挂断/清理信号打到同一 session 里的 `wing restart` 自己身上，
它死在 `stop` 与 `start` 之间；② 终端窗口关闭时，网关的存活取决于终端到底发什么信号。

**修复**（`crates/wing/src/cmd/`）：

- `start.rs::spawn_detached`：`pre_exec` 里 `libc::setsid()`，stdin 置空；顺手把 `SIGHUP`/`SIGTERM`
  在子进程里复位成 `SIG_DFL`（`SIG_IGN` 会跨 exec 继承，不然新网关会刀枪不入）。
  单测 `cmd::start::tests::detached_child_leads_its_own_session` 断言子进程 `getsid() == pid`。
- `common::ignore_terminal_hangup`：`wing restart` / `wing stop` 在窗口内忽略 `SIGHUP`/`SIGTERM`
  （`SIGINT` 不动，Ctrl-C 照常），让 stop→start 走完。
- `common::println_or_ignore`：终端已经消失时打印不再 panic（`println!` 写失败会 abort，
  把一次成功的重启变成退出码 101，`&&` 链也跟着断）。

**验收**（真网关 + 真 PTY）：终端里 `wing restart` → 网关约 1s 后回来；PTY 里 `wing start` 后
`killpg(shell, SIGHUP)` + 关 master → 网关仍在，且 `sid == pid`；新网关收到 `kill -TERM` 会死
（证明没有继承忽略位）。

### 终端抽屉多标签

- 每个标签对应独立的 terminal ID 和 PTY。点击 `+` 使用当前会话的工作区创建终端。标签关闭按钮调用 `POST /api/terminal/close`，失败时保留标签并提供重试。关闭选中标签会选中右边的标签，右边为空时选左边。关闭最后一个后显示空态，再次开合或刷新仍保持空态。
- `sessionStorage` 的 `wing-terminal:<gateway base URL>:tabs` 保存 `{ ids, activeId, open }`。`ids` 按标签顺序排列，刷新后以 `list` 核对并删除已失效的 ID，活动 ID 失效时选第一个剩余标签。新键从多标签版本开始记录。刷新后先挂接活动标签，其他标签在首次切换到该标签时回放。已经打开的后台标签继续接收输出和 `exit`，尺寸只发送给当前可见的标签。抽屉高度继续使用原有 `localStorage` 键。首次打开没有记录的抽屉时，沿用自动创建首个终端的行为。
- `⌘J` / `Ctrl+J` 开合抽屉。抽屉展开时，`⌘⇧[` / `⌘⇧]` 循环切换（Linux 等平台用 `Ctrl+Shift+[` / `Ctrl+Shift+]`，标题提示按平台改写）。终端聚焦时由 xterm 处理这些组合键，其他应用级快捷键仍让路。焦点在标签栏时，左右方向键可切换，快捷键也写进了标题提示。
- 在 macOS 使用 Node 22.23.5 运行 `npm run check`、`npm test` 和 `npm run test:browser`，全部通过。SDK 247 个单测、渲染器 169 个单测、Chrome 29 个浏览器用例。多标签用例覆盖独立输入与输出、粘贴路由、切换快捷键、resize 与隐藏、退出与回放、恢复失败重试、失效 ID、后台标签和最后一个标签的关闭。检查了暗色、亮色、空态和错误态的 Chrome 截图。本轮 Electron 验证范围为类型检查和共享渲染器用例。
