> 来源 `T/D/round2/verify/handoff.md`，原件第 1–39 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D 第二轮验证交接

**A2-05 与 A2-06/13 的指定原规模场景通过。** D+B 上 129 个具名宿主全部收到欢迎，完成边界工具调用、历史落盘和定向注销。A 的 9,437,212 字节大源与 23 字节小源各触发一个实际目标调用，重启后仍各为 `done/1`。**长 NSS 记录的启动和 workspace roots 仍有实际差异**，旧 C 的 144 目标扇出仍失败。

| 对象 | SHA |
| --- | --- |
| D+B 验证产品，分支 `verify/rp-D-r2` | `9e39af82ff9666dd13209277ace1d085657c6ef0` |
| A 控制设施，独立逐字节复制 | `7d86b00984f066282794ac4807a7eb4855c2722c` |
| 第二轮独立验证设施 | `c7cdd7f1de4ea033635aaa430f109c60ebe1b799` |
| 新实测对照 | R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，锁定 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` |

## 原规模与边界

- **A2-05**。D+B 和 PY 均 129/129 欢迎，原设三个阶段每个对端均有独特 Pong，共 **387 个**。两个边界业务回合已持久，`held-129` 真注册并调用工具，断开后 `held-2` 仍有工具。R0 新跑第 129 条 HTTP 101 后、欢迎前关闭 **1011**，128 条保持活跃。 D+B 原件（`logs/a-db/ws-named-129/wire.jsonl`） · R0 判定（`logs/a-r0/summary.json`） · 三端复算（`logs/a-boundary-audit.log`）
- **A2-06/13**。用 A 冻结设施原语料 `9,437,212` 与 `23` 字节，核大源完整持久、目标两份各一次 WS 提交与 Done、准确来源/2000 字摘要和实际 Provider 请求。重启后历史原字节和两行 SQLite 计数相同。锁定 PY 同样通过。R0 大源成功持久但大目标零调用，触发器 `failed/0`，记录 `wake signal exceeds handoff capacity`。 D+B 原件（`logs/a-db/large-wake/wire.jsonl`） · PY 判定（`logs/a-py/summary.json`） · 重启对账（`logs/a-boundary-audit.log`）
- **相邻 C 断点**。72 个请求收到 100 并挂起时，独立控制请求先返回 200，释放后 73 条均持久。144 目标场景仅 **57/144** 通过 WS 和历史联合断言，SQLite 为 **64 `done/1`、52 `active/0`、28 `failed/0`**。已直接记录 `load before delivery` 的 SQLite 队列满，以及目标路径的存储队列满。A2-06 的单大事件证据与这个并发扇出证据分别保留。 控制 ACK（`logs/db-wake-adjacent-final/wake-controls.log`） · 扇出结算（`logs/db-wake-adjacent-final/wake-fanout144.log`） · 网关故障（`logs/db-wake-adjacent-final/wake-fanout144-artifacts/gateway.log`）

## Settings 与 NSS

| 路径 | 本轮实网结果 |
| --- | --- |
| Settings 保存、回执和失败 | D+B、R0、PY 两次保存均以同一指纹串联 HTTP 回执、备份和两个具名 WS 上的各一次顺序通知。密钥占位回填后盘上值保持。真实模型请求携带第二代 system prompt。409 stale、200/`ok:false` 校验失败、实际写目录权限错误 500 保持主文件和备份。D+B 的真实 TCP 测试另核 A Fleet 结算暂停时 B 已发布、保留 A 备份、断开 A 后两个通知照序。 D+B 公开回执（`logs/settings-db-verified/summary.json`） · TCP 单测（`logs/settings-fleet-order.log`） |
| 长记录冷启动 | 同 UID 的 65,536 字节有效 GECOS，HOME 不存在，私有 NSS 的默认 1024 字节 `getpwuid_r` 返回 **ERANGE 34**。PY 默认和显式绝对 WING_HOME 两案正常进入业务。R0 和 D+B 两案退出 **1**，`gateway configuration failed: user home directory is unavailable`。正常 CLI 的实际失败在 `config::boot` 的 `dirs::home_dir`，B 的 `platform::resolve_paths` 是另一处同依赖的路径，应一起核对。 D+B（`logs/nss-db-delivery/summary.json`） · 锁定 PY（`logs/nss-py-delivery/summary.json`） |
| 工作区 | 短记录启动后换长记录，D+B/R0 的 `roots` 返回 200 但仅有 cwd，PY 列 home 与 cwd。三端均能按绝对路径读原始正文，确实不存在的 stat 为 404，真实 EACCES 为 403。补线位置 `tools/host/workspace.rs::roots`，应使用同一条支持 ERANGE 的当前 UID 解析。 工作区对照（`logs/nss-db-delivery/summary.json`） |
| 终端及 Fleet | 在已运行网关上换长 NSS 记录，D+B 的缺省、`~`、`~nss-current` 创建均 200，真实 PTY 经 WS 执行 `pwd` 后核对实际目录及 PID 回收。R0 前两案 400，具名 200。Fleet 的新 alias 真发现、代理正文 200，真实 SSH 退出后 offline、代理 502、PID 和控制目录收净。真正当前 UID 无记录时，三端都丢弃 workspace home，绝对路径仍可读。终端缺 home 是 PY 500、Rust 400，Fleet refresh 是 PY 500、Rust 503。真实不存在的 cwd 均 400。 三端完整 NSS（`logs/nss-db-delivery/summary.json`） · PY 错误原件（`logs/nss-py-delivery/runtime-switch-gateway.log`） |

Fleet 另复验了早响应等完整上传、断开取消、正常 trailer 与 WS 显式环境门槛。锁定 PY 可接 32,769 个重复头，D+B 返回 502。同一大未完成头两侧 502。超长拒绝体 chunk 和 trailer 行仍是 PY 502、D+B 429。真实使用的深 JSON/YAML 和 alias 表示差异同样复现。现有 HTTP/1、共享值表示和正则接线交原归属，Memory/Trace 与 Audit 待指定 C 以后核验。 Fleet PY（`logs/fleet-py`） · Fleet D+B（`logs/fleet-db`） · 深设置（`logs/config-db.log`）

## 门禁和原件

`cargo build --locked --bin wing-gateway`、fmt、Clippy、diff、注释和注释自检全部通过。全包库测试 **1055 过、3 败**，入口 **4/4**。D 域 **545 过、1 败**。全包三败为 Aside 仍期待旧限制、Compaction 消费 Retry 屏障、同 SID ReadImage 撞旧 C 存储队列。D Linux 生产行覆盖率 **93.30%（28,234/30,260）**，达到 90%。并行插桩另有一次大 replay 订阅 HTTP 超时，同名原断言独立插桩执行通过，原并行非零保留。实际 Cargo 使用独占验证树的 `./target`，将标准 ELF 拷入新材料副本；R0 按前轮自有 SHA 验证 ELF 再复跑。 标准门禁（`logs/checks.log`） · 生产覆盖（`logs/db-coverage/summary.log`） · 独立 replay（`logs/db-replay-alone/run.log`）

最初 NSS 夹具缺 WS 尺寸、把 PY 真 500 当 JSON、把提前出口日志当监听就绪，并曾把异步 Fleet `connecting` 当作终态。原件全部保留。最终用明确尺寸、真实内核监听、私有当前账户和进程退出见证。PY 默认请求压缩时对 Fleet 固定长度回包的原始失败另存，NSS 正向正文单独指定 `identity`。Settings 首轮用报告投影查系统正文漏掉了原 `role=system`，补验直接核对三端上游请求原值。 首次 NSS（`logs/nss-py-first/run.log`） · PY Fleet 压缩原件（`logs/nss-py-complete/startup-long-default-gateway.log`） · 首次设置（`logs/settings-db/run.log`）

本轮为独立验证交付，原独审结论和前轮报告继续留存。没有派工或新增审查，所有测试进程已结束。新产物进入原 SID 时，优先按相同 A 输入、长 NSS 冷启动和 workspace roots、144 扇出及 settings 回执复验。 [增量决策表](decisions.md) · [台账](ledger.md) · 设施复现入口（`verification/README.md`）

## `dff5d8f8` 合流终验交接

A2 原大、小 Wake 各一次，重启后各 `done/1`。第 129 个具名宿主、Settings 和长 NSS 全部原正向用例通过。旧客户端对真实宽值 Notice 丢单帧并继续同一回合，D 配置、Fleet 与相邻 C 残差均有分层实证。 终验交接（`final/handoff.md`）
