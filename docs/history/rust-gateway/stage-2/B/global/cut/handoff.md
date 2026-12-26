> 来源 `T/B/global/cut/handoff.md`，原件第 1–38 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B 重订切点与跨域物理顺位补证

输入产品 `a664cde0a07330a322ea33537bbc386457a3066f`。本轮实网发现过滤器合流倒序，产品修复提交 `0f9a20163a1558b4072417d070f754c212c19220`，父即本轮输入。锁定 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，全局审查冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`。旧 `join` 与 `followup` 原地保留，本目录有独立 Git。 [旧全局](../join/global-disposition.md) · [上轮补修](../followup/global-disposition.md)

## 正 B1 与架 S1 的原场景

原 `global_replay.py` 沿用同一 Provider 首正文门及同物理连接先等较晚 side-turn 终态才解除初始编码的脚本，在输入 SHA 的全量、过滤、取消三个场景均触及原 25 秒期限。该脚本等待先于自身开门，实际较早主回合的物理位置拦住了同连接较晚 side-turn。原件保留。新探针额外用物理独立 WebSocket 连接订侧 SID，门内完整读到原 side-turn 的正文、`turn_result`、`done` 和 HTTP ACK。镜像端独立收到主回合 `text`、`assistant_turn`、`turn_result`、`done`。测试连续读目标物理连接，门内完成真实 Pong 且没有前缀、主回合终态或侧回合越序。门后继续校验同一物理线的全部帧、顺序、唯一性、内容和磁盘 UUID。时限仍为原 25 秒。 原始三案（`resume/original.status`） · 原场景栈（`logs/original-replay-replay.log`） · 修后门内读数（`logs/fixed-success.log`）

输入 SHA 的全量成功、取消和两个候选竞速经上述精确门控通过。输入 SHA 的过滤场景，独立端实际收到 `text → assistant_turn → turn_result → done`，同一重订连接却先写旧独有 `turn_result`，再写新独有 `assistant_turn`，两条原帧明确了真实倒序。首轮补充脚本误把公开 `working` 写成 `running`，原失败保留，按公开枚举修正夹具后重现相同物理序列。 输入全量（`logs/shape-corrected-success.log`） · 输入取消（`logs/observed-cancel.log`） · 输入竞速（`logs/observed-generation.log`） · 过滤独立端（`logs/shape-corrected-filters-witness.jsonl`） · 过滤物理倒序（`logs/shape-corrected-filters-same.jsonl`） · 夹具首错（`logs/observed-filters.log`）

修复复用每物理连接的顺位。候选独有帧准备时只记录已存在的前序位置，没有入场或阻住公共 FIFO。成功提交后，由仍持有实际顺位的初始前缀保护，在正确的前序之后插入这些刚获资格的帧。已经选定、已收费的旧独有及共用帧继续使用原位置，候选取消只恢复旧流。直属顺位测试覆盖前缀、共用、候选独有、旧独有及后续全局帧。 产品提交（`logs/fixed-product.sha`）

修后输入完全相同的全量、旧独有/新独有/交集、取消及两个有效候选竞速均通过。成功切点的 `sync_session` 为 `working`，其消息不含尚未发布的正文。放门后 `text → assistant_turn → turn_result → done` 各一次，后续侧 SID 正文及终态依序到达。取消在初始 native 门仍扣住时恢复旧代，侧 SID 在旧回合之后也结束。终态 UUID 对账真实历史。第三次连续重订为 `idle`，同一正文两次实际发布各有不同历史 UUID，完整快照按磁盘原序保留两条。候选竞速两份真实编码都停在门内，HTTP 409/200 且只出现一个新前缀。 全量（`logs/fixed-success.log`） · 过滤后物理线（`logs/fixed-filters-same.jsonl`） · 取消（`logs/fixed-cancel.log`） · 两个候选（`logs/fixed-generation.log`） · 真实历史（`logs/fixed-filters-history.json`）

同连接设置组合中，主回合终态已由独立物理端完整见证，设置 HTTP 200 和独立端指纹可在门中取得。原物理连接放行后准确收到主回合终态、`settings_changed`、更晚侧 SID 的顺序，后续同内容回合继续正常。锁定 PY 的同步回放没有 native 半途编码门，本轮按同 Provider 输入复验全量及过滤的公开同步快照、终态、后继和同内容两条历史。R0 原公开实证仍有旧流和新快照后各一次终态。 组合物理线（`logs/fixed-settings-cut-same.jsonl`） · 独立指纹（`logs/fixed-settings-cut-witness.jsonl`） · PY（`resume/locked-py.status`） · R0（`../join/logs/r0-cut-replay-replay.log`）

## 架 S1、架 B3、正 S5

输入 `a664cde0` 与修后 `0f9a2016` 分别各跑五个原案例，均通过。真实持久 `diff_content` 顺序先于 `settings_changed` 和有效列表增量，撤销 generation 1 时只见 generation 2 的新目标行。具名双用途连接门内有 240 个普通小单帧，工具在第 1 个普通帧后真实抵达并返回，磁盘核工具结果，独立 Pong 可达。S5 真实 GET 输出 12,583,371 字节，native send 已成功而未领走，取消后 `gateway wire` 析构且该作业 tracker 为 1，门内独立 GET 200，实例锁在析构门内保持，SIGTERM 最终退出 0。 输入五项（`resume/ancillary.status`） · 修后五项（`resume/fixed-ancillary.status`） · 工具（`logs/fixed-tools.log`） · 真实 Codec（`logs/fixed-codec.log`）

## 执行与边界

- `probe/global_export.sh final-cut a664cde0…` 与 `probe/global_export.sh cut-fixed 0f9a2016…` 从真实 Git 对象导出，唯一源码装夹为已冻观测脚本。`probe/accept-initial.sh` 保留原脚本入口。`probe/run-cut.sh` 与 `probe/validate-fixed.sh` 跑正文、终态、取消、设置组合及两个候选。公开 API 测试独立网络、PID、HOME 和 WING_HOME。构建锁定 Cargo 和 jobs 2。 输入工件（`logs/final-cut-build.log`） · 修后工件（`logs/cut-fixed-build.log`）
- 本轮发现实际产品错误，因而用修后 SHA 重跑完整门禁、原传输矩阵及原版三轮。纯候选没有物理顺位，已有实际顺位的分支才形成同物理 FIFO。独立物理连接持续推进。锁定 PY 用同步区间完成初始快照，下游没有对应的 native 初始编码停顿入口。 静检与整包（`resume/gates.status`） · 传输矩阵（`resume/regression.status`） · 原版三轮（`resume/wire-originals.status`）

## 修后原 B 矩阵

20 个原 TCP 子项、五个实际 errno 场景通过。覆盖 529、256+256/默认 512、65 个工具回放、交集与独有、跨 SID、正常和取消 rebind、实际慢 Aside、真实 tip 交错。追加五个真实 33×4 MiB Write 对照，含旧独有、共用、仅候选、成功和取消。首投影门内 31 帧持费跨成功与取消原样保留，后续超过原物理阈值的实例收 1013。仅候选门内零计费。健康端均收全 33 事实、实际响应 ACK、`turn_result`、`done`，按磁盘 UUID 和完整字节核对。上一轮真实 Hub A 返回 409、B 返回 503 后旧流仍在及四类 Aside 也通过。 20 子项（`resume/regression-tcp.log`） · errno（`resume/regression.status`） · 原规模压力（`resume/exact-pressure.status`） · 旧流及 Aside（`resume/remaining.status`）

锁定工件的原版分片三轮各 3/3，每轮两条健康端各核 120 段正文、实际终态和历史释放。原生 134,218,621 字节首回放 HTTP 200、实际 1013、独立健康端 ACK/完整内容和 `done`。真实工具原版 4/4、A 八项及同物理晚发 UUID 零重复收费均通过。精确 134,217,728 字节已准备后，实际设置仍返回 200 和 `Overloaded` 警告，健康端收到同指纹，精确满额端 1013。9986 层原件、两类真 Provider 请求、深 WS、大回放和标量 Notice/Cancel 均通过。 三轮及原控制（`resume/wire-originals.status`） · 设置实际满额（`logs/cut-settings-full.log`） · 深历史七项（`resume/deep.status`）

## 整包与风险

修后普通完整库 **1204 通过、2 失败、5 忽略**，入口 **4/4**，doc 0 项。两项失败与输入 SHA 普通包同名，分别为 C steer 的 1025 档触及原 90 秒截止、归档轮转触及原 30 秒截止。各自的早期历史同名失败也留有原件。这两项的 C/存储实现与时限均未改，普通全包未重跑。新物理顺位、原绑定拒绝、128 MiB 精确和 +1、两条原大回放均通过。 修后普通包（`logs/final-suite-lib.log`） · 输入普通包（`../followup/logs/exact-suite-lib.log`） · 普通入口（`logs/final-suite-bin.log`）

修后串行 LLVM 库 **1206 通过、0 失败、5 忽略**，两档 steer 与归档轮转亦通过。生产 B 库 **7679/8487（90.48%）**，全 Gateway 生产库 **62211/67814（91.74%）**，生产 `owner/stream.rs` **689/840（82.02%）**，主入口 **54/55（98.18%）**。锁定 build、fmt、严格 Clippy、注释预算与相对 R0、全局冻结及输入版本的差异检查通过。严格 Clippy 保留已有 Cargo manifest 提示。普通与 LLVM 全包结果分别留存。 LLVM 全包（`logs/final-suite-coverage-tests.log`） · B 行覆盖（`logs/final-suite-coverage.log`） · 全库行覆盖（`logs/overall-coverage.log`） · 主入口（`resume/final-suite-main-coverage.log`） · Clippy（`resume/final-suite-clippy.log`）

独立 B 域 **130/130**。最终产品及验证设施树洁净，记录的全部实测进程已退出。旧 `join` 和 `followup` 的原件完整保留，补证原件和发现的普通包、原夹具失败也全部纳入摘要。 独立域（`resume/final-domain.log`） · 证据摘要（`evidence.sha256`）
