> 来源 `T/D/terminal/ledger.md`，原件第 1–32 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-terminal 台账

| 角色 | SID | 上级 | 工作区 | 模型和工具 | 通知 | 起止 SHA |
| --- | --- | --- | --- | --- | --- | --- |
| Executor | `〔会话标识〕` | `〔会话标识〕` | `〔本地路径〕` | `〔执行身份〕` high，Bash、Edit、Read、ReadImage、Write、AskUserQuestion（禁用提问） | 默认 done,ask | `a97bd697550c1f79ef5fb9ee933c834252755772` → `53e78797252fc0da72cf24a418dc08c7be767890` |

- 2026-12-25 03:33 +08 接单。03:34 起追踪 PY、Rust、Uvicorn/Tungstenite 和跨域入口。
- PY 只读副本使用 `git archive 3969411147d84ad89946a90a1cc1a3e16a94dc95` 到 `baseline/py-src`。离线 `SETUPTOOLS_SCM_PRETEND_VERSION=0.0.0 uv sync --frozen --offline --package wing-gateway --no-dev`，版本变量补齐导出无 `.git` 时的构建元数据。依赖锁未改，日志 `logs/py-sync-version.log`。
- R0 只读副本使用 `git archive a97bd697550c1f79ef5fb9ee933c834252755772` 到 `baseline/rust-src`，`cargo build --locked --bin wing-gateway`，原始日志 `logs/r0-clean-build.log`。R0 二进制 SHA256 `c6388e886f806351185d40d6376e1a17ec3e6d5ee2f27522c33591298044deee`。
- 验证设施独立 Git `verification/`，初始冻结 SHA `95b4ef94a294809b273c404d6d458109423fe1dc`。验证进程进入独立 user/PID/net/mount namespace，回环网卡启用，各运行有独立 HOME/WING_HOME/session/TMPDIR、端口及 PID 检查。
- 风险与跨域点见 `decisions.md` 的 D-terminal-17 至 19。材料 `logs/` 与 `runs/` 记录原始正反对照；本域产品仅由独立终端树写入。

- 2026-12-25T03:57:09,768069623+08:00 提交产品 `64530af97be8ba9d30bdcb68cec9433e846d0b24`，仅 `tools/terminal/`。建独立只读审查树 `〔本地路径〕`。首次 pre-commit 自动同步需重编无关 Python/Rust CLI，超时后用锁定缓存 Ruff 0.17.6 加 UV_NO_SYNC 完整运行原钩子。

- 2026-12-25T04:02:47,225000061+08:00 提交启动取消与运行故障回归 `9bd341682dbd29f230a14079c9d8adfe4ced3f76`，审查树已快进至该提交，使用唯一正确性审查任务书 `review-task.md`。

- 2026-12-25T04:04:10,914895656+08:00 派出唯一直接正确性审查 `〔会话标识〕`，上级 `〔会话标识〕`，工作区 `〔本地路径〕`，HEAD `9bd341682dbd29f230a14079c9d8adfe4ced3f76`，模型 `〔执行身份〕`，工具 AskUserQuestion, Bash, Edit, Read, ReadImage, Write。默认 done,ask，登记回执 `review-run.json`、`review-info.json`。下一步立即长等整支静息。

- 2026-12-25 04:04:10 +08 唯一 Reviewer `〔会话标识〕` 启动，回执 notify id 422，事件 done,ask，目标为本 Executor。用 `wing wait <SID> --timeout 1800 --json` 及 1950 秒 Bash 预算等待，工具 585 秒返回 idle/success。随后收到该 SID 的整支静息 done 信封，subtype success、turns 18，去重收口。successful turn 表示审查任务结束，审查报告判定候选需返修。
- 2026-12-25 04:14 起按 `review.md` 逐项处置 B1–B3、S1–S2，未再派审或继续 Reviewer。B4/B5、S3 的共享接线交专职 〔执行身份〕，见 `handoff.md`。审后生产分支当前 `53e78797252fc0da72cf24a418dc08c7be767890`，独立验证设施 `b719156071abb68658b0d475e5afee436bf05335`。原审候选二进制另存 `wing-gateway-reviewed` 以便修复前后反向对照。

- 2026-12-25T04:33:43+08:00 交付 `53e78797252fc0da72cf24a418dc08c7be767890`，验证设施 `b719156071abb68658b0d475e5afee436bf05335`。38 常规测试及 38 插桩测试通过。10 项真网关在标准与插桩二进制上各全通过，终端 Linux 行覆盖 90.43%（真网关与单测合并）。build、Clippy、fmt、diff 与注释门禁通过。执行树、只读审查树和验证设施工作树均干净，自有最终任务与网关进程均结束。剩余共享 JSON、terminal WS 保活/关闭握手、B/C 并发接线与 macOS 验证见 `handoff.md`。

- B4/B5 继续返修沿用 Executor `〔会话标识〕`，工作树 `〔本地路径〕`，起点 `53e78797252fc0da72cf24a418dc08c7be767890`，候选 `4fbc8eb3ab816ffc3859f06cac86eec32047c97c`，冻结设施 `4ba5787818bf50a9072c1bac5cde520109cbef7a`。沿用已静息的 Reviewer `〔会话标识〕` 报告，未派新会话。B4/B5 在终端域处置，详细证据及剩余共享接线见 `decisions.md`、`handoff.md`。

- 2026-12-25T04:51:28+08:00 本轮交付 `4fbc8eb3ab816ffc3859f06cac86eec32047c97c`。39 项常规和 39 项插桩测试通过，标准及插桩网关各 14 场通过，合并 Linux 生产行覆盖 91.06%。Build、Clippy、fmt、diff 与注释检验通过。已核查本域运行进程和所跟踪的 shell 为静息，产品、原审查树和脚本库均干净。已在 `handoff.md` 记录完全背压时停机排空差异和 B/C 既有集成验收项。

- 2026-12-25T05:45:50+08:00 整组正 B4 返修。Executor 原 SID `〔会话标识〕`，产品树 `rp-D-terminal` 从 `b601787adb3258bf5029fb66f7e43a089d69e12d` 开始，提交 `09aa4f149494516962d22e707a8a32e091143333`，设施 `e3e54e1bd13c4586e9ddd79cd69dcda4cc92651e`。只读核对整组双审、独立验收 handoff 和 B `e212f165`。没有派发或复审。已审/PY/R1 的原始 socket 证据和 B 排空交接见 `group-fixes.md`。

- 独立设施续冻 `13ba11d3ae9bd7c76f3fb569df74d4ec66236067`，新增已在终端真实网关运行的 `legacy-platform-grace` 与 `shutdown-peer-abort`。旧 D 五秒 grace 过后保持完整输出及清理，退出 1。真实 peer abort 后正常收口。

- 2026-12-25T05:52:40+08:00 最终产品 `09aa4f149494516962d22e707a8a32e091143333`，设施 `5072b7ceec40b48c9cd9fcfbe8049464db3755ae`。标准/插桩真实网关各 17 项，另有标准网关 2 项跨平台宽限和真实断连，常规/插桩单测各 40 项；标准构建、Clippy、fmt/diff/注释通过。基于实际生产 ELF 的 LCOV 行坐标合并命中 1735/1896（91.51%）。无在途编排与遗留本域测试进程。
