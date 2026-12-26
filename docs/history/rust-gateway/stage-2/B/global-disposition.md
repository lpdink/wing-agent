> 来源 `T/B/global-disposition.md`，原件第 1–34 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# B 全局双审处置

最终交付 `0f9a20163a1558b4072417d070f754c212c19220`。冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。对应 [正确性](../global/correctness-report.md) 和 [架构](../global/architecture-report.md)。[初次四端对照](global/join/global-disposition.md)、[交接窗口补测](global/followup/global-disposition.md)、[最终验收](global/cut/handoff.md) 依次保留。下文以最终物理帧序和实测为准。中间版 `b04fb871`、`a664cde0` 的负例单独归因。

## 正 B1　成功重订后的权威快照

**已修复。** `4a87f822` 在原 owner 捕获快照时建立同一物理实例和 SID 的交接。`ed5e19ec`、`b04fb871`、`7498233a`、`889e00c8`、`a664cde0` 保留旧流至有效候选被确认，真实 Hub 在成员锁内核对匹配项再退役旧代。`726f3257` 保留刷新资格判断。最终 `0f9a2016` 修复旧独有 `turn_result` 越过新独有 `assistant_turn`，与架 S1 共用内部 `boundary/event.rs::PublicationTurn`，不改变公开协议。仅候选匹配的事件记录前序，成功提交才取得位置。已选旧代和共用事件原位置和实际收费各保留一份，撤销恢复原流。

- PY（`global/cut/resume/locked-py.status`） 的路由接入、快照和入队处于一个无挂起区间。相同 Provider 输入可对照公开顺序，不能复刻 Rust 编码期间的停顿。R0（`global/join/logs/r0-cut-replay-replay.log`） 重复终态，冻结（`global/join/logs/frozen-replay-replay.log`） 先发终态再发不含结果的旧快照且未补回。
- 最终五案（`global/cut/resume/fixed-cut.status`） 全过。门内独立连接见主回合及侧 SID 的 ACK、正文和终态。原物理连接从 `working` 快照按 `text → assistant_turn → turn_result → done` 各一份向前推进，后续设置及侧 SID 不超车，再重订见 `idle`。同内容两轮对应两份持久 UUID。成功（`global/cut/logs/fixed-success.log`） · 过滤原帧（`global/cut/logs/fixed-filters-same.jsonl`） · 取消（`global/cut/logs/fixed-cancel.log`） · 双候选 409/200（`global/cut/logs/fixed-generation.log`）。另测 A 越过首次检查后被 B 取代，B 再失败，原流仍能收后继。真正替代 409 与普通失败 400 保持区分。补充原件（`global/followup/logs/checked-race.log`） · 末轮竞态及 Aside（`global/cut/resume/remaining.status`）
- 早期夹具在开门前等待同一物理连接更晚的侧 SID，三个场景均触及 25 秒原限。首败（`global/cut/resume/original.status`） 留存。新证人使用独立物理连接，同时持续读原连接核顺位，保留原时限与全部完成断言。这一调整实际捕获了 中间版倒序（`global/cut/logs/shape-corrected-filters-same.jsonl`）。

## 正 S5　结果通知到认领之间的取消

**已修复。** `c7ca6a2c` 由 `platform/blocking.rs` 原生工作线程保留未认领的结果和 tracker，取消时由该线程析构后释放。正常认领后所有权交给接收者。覆盖新建和复用、先取消、真实派发失败和关闭。

PY（`global/join/logs/py-codec-resume.log`） 与 R0（`global/join/logs/r0-codec.log`） 以同字节 GET 中途断开及独立连接见证，两者均无同构结果槽。冻结（`global/join/logs/frozen-codec3-codec.log`） 成功通知后取消在 Tokio 线程析构，本任务计数 0。最终（`global/cut/logs/fixed-codec.log`） 输出 12,583,371 字节，析构时线程为 `gateway wire`，本任务计数 1。独立 GET 200，实例锁仍持有，放行后正常退出 0。未引入跨任务工位。

## 架 B3　持续单帧事件与具名工具

**实测未复现饥饿，保留调度并补回归。** `dbe820d1` 增加直属回归。冻结版 `platform/ws/connection.rs::Writer::event` 中仅 `yield_now()` 限于非首帧，`tools.try_recv()` 在每个正常计费帧都执行。因此外层偏向事件不会让持续就绪的小事件永久排斥工具。

同一具名 WS 注册工具并订阅，240 条普通小帧与真实调用同待发。PY（`global/join/logs/py-tools.log`） 在第 0 条后、R0（`global/join/logs/r0-tools.log`） 第 120 条后、冻结（`global/join/logs/frozen-tools.log`） 与 最终（`global/cut/logs/fixed-tools.log`） 均在第 1 条后收到调用。最终待发 34,406 字节，工具回复真实落盘，普通帧原序、独立 Pong 和终态通过。PY 由宿主发送锁直发，Rust 单 writer 保留已开始的帧。原超时、真实写错、半帧取消和迟回包语义保留，原工具四例通过。原版状态（`global/cut/resume/wire-originals.status`）

## 架 S1　同连接已获资格普通事件顺序

**已修复。** `f6d1348c` 统一 session、全局、定向和真实就绪列表事件的物理顺位。`7498233a`、`726f3257`、`0f9a2016` 覆盖重订、刷新与候选交错，协议帧保持原路径。有效列表帧必须有实际代次和序号。取消释放位置及真实费用。同一物理连接上已选事件可约束后发帧，未获资格的候选不占位，独立连接持续推进。

- PY（`global/join/logs/py-settings.log`） 与 最终（`global/cut/logs/fixed-order-settings.log`） 为已选事实先于设置通知，R0（`global/join/logs/r0-order-settings.log`） 和 冻结（`global/join/logs/frozen-order-settings.log`） 反序。列表见 冻结（`global/join/logs/frozen-list-final-order-list.log`）、修后（`global/cut/logs/fixed-order-list.log`） 和 撤销（`global/cut/logs/fixed-order-list-cancel.log`）。无任意定向发布的公开 HTTP 入口，`Audience::Client` 由生产 registry 及真实 TCP 测试覆盖。重订与设置同连接原帧（`global/cut/logs/fixed-settings-cut-same.jsonl`）
- 真实 33×4 MiB Write，首投影未放行，成功（`global/cut/logs/exact-pressure-pressure-success.log`） 的 31 帧 130,034,192 字节，取消（`global/cut/logs/exact-pressure-pressure-cancel.log`） 130,034,194 字节。各案切换前后持费不变，下一帧触发 1013，独立健康端收齐 33 份。仅候选匹配时门内零计费。满额设置（`global/cut/logs/cut-settings-full.log`） 134,217,728 字节时保存 HTTP 200，真实 Overloaded 警告、健康通知及超额端 1013 均可见。同输入 PY（`global/followup/logs/py-write-observe.log`） 的两个全量订阅在同步突发下均触顶，单订终态的独立连接收到持久 done，33 个文件与事实已核。两端排空速度存在差异。

## 验收与未决

最终普通库（`global/cut/logs/final-suite-lib.log`） 1204 通过、2 失败、5 忽略。C 的 1025 steer 与归档轮转分别触及原 90 秒和 30 秒，未改变截止或重跑求绿。LLVM 库（`global/cut/logs/final-suite-coverage-tests.log`） 1206 通过、0 失败、5 忽略。独立域 130/130，入口 4/4。Gateway 生产库行 62211/67814（91.74%），B 库 7679/8487（90.48%），入口 54/55（98.18%）。构建、fmt、严格 Clippy、注释预算与差异检查通过，保留 manifest 既有提示。原矩阵（`global/cut/resume/regression-tcp.log`） · 五项真实故障（`global/cut/resume/regression.status`） · 深历史（`global/cut/resume/deep.status`） · 原分片与 A 控制（`global/cut/resume/wire-originals.status`） · 证据清单（`global/cut/evidence.sha256`）。架 S3 本地握手归 D，Hyper 入站另裁。未改上述入口、客户端或公开协议。
