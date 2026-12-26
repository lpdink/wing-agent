> 来源 `T/B/global/join/handoff.md`，原件第 1–38 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B 全局审后退修交接

产品 `b04fb8719343f0890d6e40ef35671aca4bb70016`，从 `44562e4b166291e3ea8d2415332e04e8a989cde8` 继续。本轮仅动 B 的 platform、session/http、session/owner/stream.rs 和直属测试。沿用 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`、R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。四项接口、原始交错、实网证据、承认的能力差异见 [逐项处置](global-disposition.md)。

## 命令及证据

|验证|入口与原件|
|---|---|
|锁定源、同输入冻结和修后|`probe/global_export.sh` 从产品对象导出，`probe/global-run.sh` 执行隔离 API。`probe/codec-run.sh` 使用物理 FIFO 见证原生缓冲释放。`probe/final-api.sh final2-audit` 串行运行终验。 源码导出（`logs/final2-audit-build.log`） · 终验状态（`resume/final2-api.status`）|
|原运输矩阵|`probe/global-matrix.sh final-matrix b04fb8719343f0890d6e40ef35671aca4bb70016` 复用上一轮强度和原断言，导出新独立验证副本。 矩阵状态（`resume/final-matrix.status`） · TCP 子项（`resume/final-matrix-tcp.log`）|
|原分片、大历史、初次超限|`probe/global-stock.sh repair` 在 B 主要修复版 `4a87f8226712ebde16308511467d59956d31907b` 构建锁定 release。原版 `test_frame_chunking.py` 三轮各 3/3，健康流独立审计通过。真实超限原生 134,218,621 字节冷历史 HTTP ACK 200、真实 1013、独立健康端完整终态及同名再接入均通过。 三轮（`resume/stock.status`） · 审计（`resume/repair-frames-audit.log`） · 真实超限（`resume/repair-native-oversized.log`）|
|真实工具期限|原版 Probe 4/4，含不发过期工具和迟回包取消。 原版（`resume/original-remote.log`）|
|包测试及静态|`probe/closure.sh` 绑定最终提交，`cargo build --offline --locked --bin wing-gateway`、普通 package、串行 LLVM package、域测试、入口覆盖、`cargo fmt --all --check`、`cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings`、注释预算、与 R0 和冻结的 `diff --check`。 执行状态（`resume/closure.status`）|

隔离使用各次测试自己的网络、PID、HOME、WING_HOME、tmp 和真实本地磁盘。Cargo jobs 2。发布版与 instrumented 工件有各自哈希。上一轮证据保留在原绝对路径。不改变平台 HTTP 入站、WS 握手、C/D 其它职责、客户端、公开 wire、Cargo 或资源策略。 本轮清单（`evidence.sha256`） · [旧阶段](../../phase4/join/handoff.md)

## 已知边界和原件留存

- 正 B1 为保证一个权威快照，切点后的旧活动普通发布暂留于对应的物理实例与 SID 交接。待定稿或撤销后选择旧或新路线，再逐帧收费。跨 SID 与独立物理连接可继续，已获得其他顺位的通用发布按同连接顺序结算。锁定 PY 同步快照没有该停顿窗口。两个子阶段的候选取消应分别验证，HTTP 旧请求的取消与 native 资源真正释放都保留观测。
- 正 S5 未认领结果占用它原来的 worker 生命周期，直到领走或析构完成。正常认领后的业务对象沿各自生命周期。结果认领已完成与工作仍停在原生编码/析构是不同的观测状态。
- 架 B3 为已验证的首帧工具机会，不引入批次，比对保留直发时点差异。架 S1 列表在实际帧就绪并核对代次才获得顺位，后台单纯的列表来源通知不占用它，跨连接没有等待。
- 首次导出 fixture 三份构建出 E0382，修独立用的 Arc clone 后以新标签构建。R0 第一次从持有 HTTP 绑定锁的位置门控未取得正确拆分，保留超时，第二次在真实校验编码进入后、绑定前门控。PY codec 首次 cold GET 404，实际 API 必须 resume，保留首次记录。初次列表脚本误把事实选取前的列表通知当反例，并曾依赖创建时通知及错误的 `title` 字段。最终使用事实已扣住后实际 `update` 和原有 `name` 字段。首批矩阵计数器动态库缺失的红项原样保留，移入冻结动态库后恢复原断言。一次已完成全部子项后的 shell 读取修订中脚本报尾部语法错误，原件留存。涉及这些 fixture 的结果与产品失败分开列。 首轮构建（`resume/audit-build.status`） · R0 首门（`logs/r0-replay-replay.log`） · PY 首次 cold（`logs/py-codec.log`） · 列表首判（`logs/fixed-order-list.log`） · 矩阵先前结果（`resume/matrix2-tcp.log`） · 脚本原件（`resume/final-api.status`）

前一产品阶段 `dbe820d19608d2be9121e251dbaf1cf5a1c16e73` 的普通库及串行 LLVM 均 **1202 通过、0 失败、5 忽略**，入口 4 通过。B 库生产行 **7638/8445（90.44%）**，整体生产库 **62097/67682（91.75%）**，入口 **54/55（98.18%）**。该执行早于最后两处候选换代修复，下面另列最终 SHA 的服务端与覆盖率。 前阶段普通（`logs/repair-suite-lib.log`） · 前阶段 LLVM（`logs/repair-suite-coverage-tests.log`） · 覆盖率分母（`logs/repair-suite-coverage.log`）

满额设置的首轮额外装夹用物理 TCP 窗口维持，未获得完整的关停证据，超时原件保留。随后使用同一连接预备帧顺位门，严格验 128 MiB、公开设置警告、健康端指纹和慢端实际 1013。满额事件测试的正常半帧/在途语义由原 TCP 套件覆盖。 TCP 首次装夹（`resume/final-settings-recycle.log`） · 满额原件（`resume/final-settings-fault2.log`）

## 最终 SHA 实测

- 最终锁定工件的原版 `test_frame_chunking.py` 三轮各 3/3。六条健康流分别核 120 段、有序正文、唯一终态和历史释放。原生首回放 134,218,621 字节，原版两条大回放通过普通完整库，额外 TCP probe 见 HTTP 200、真实 1013、独立健康 ACK、完整正文和持久 `done`。A 八项、旧真实工具四项全部通过。 最终原版（`resume/final-originals.status`） · 双健康流（`resume/final-originals-audit.log`） · 超大回放（`resume/final-originals-oversized.log`） · A 控制（`resume/final-originals-a-controls/summary.json`）
- 最终矩阵 20 个 TCP 子项及五个真实 errno 场景通过。33 次 4 MiB 真 Write 下，门内 31 个实际帧共 130,034,628 字节，下一帧 4,194,666 字节，收到实际 1013。健康端 33 个事实按磁盘 UUID 顺序、ACK、完整正文、`turn_result/done` 均通过。不同 SID 独立，下一同 SID 发布也能在首项 native 门内完成实际准入。真实 EAGAIN 的文件和持久事实仍在，受影响订阅 1011，健康端收到错误终态。相同物理 WS 重订旧 UUID 由实际 replay 呈现，晚发零额外收费，继续 `done`。 原矩阵（`resume/final-matrix-tcp.log`） · 33 Write（`resume/final-matrix-fact-pressure.log`） · tip（`resume/final-matrix-fact-tip.log`） · 实际错误（`resume/final-matrix-fact-errno.log`） · 同连接 UUID（`resume/final-originals-uuid-same.log`）
- 最终普通完整库 **1203 通过、0 失败、5 忽略**，入口 4 通过，doc 0 项。128 MiB 精确与 +1、首次超限、完整刷新、半帧取消、物理提交时的取消回归均在普通完整库成功。 普通库（`logs/final-suite-lib.log`） · 入口（`logs/final-suite-bin.log`）

最终深历史七项通过。9986 层原字节 SHA-256 `fcf71f4e138c5d49372ee906c2b237e05ab969af095d81a961f399ba8b9182a1` 从真实冷目录到两类 fork、释放与重开保真。OpenAI、Anthropic 的 1100 层与宽整数、真实 8 MiB 分片及旧真实解码器的 Notice/Cancel 都复验。原大历史 68 MiB 与带转义更大档保留初始与刷新完整内容，17 MiB HTTP 输入仍整行落盘。 9986 原件（`resume/final-deep-9986.log`） · 大历史（`resume/final-deep-large-history.log`） · 七项状态（`resume/final-deep.status`）

最终串行 LLVM 库 **1203 通过、0 失败、5 忽略**，两条原大回放、两档 steer 和归档均通过。独立域 **128/128**。B 库行 **7662/8469（90.47%）**，整个 Gateway 生产库 **62139/67720（91.76%）**，`owner/stream.rs` 单文件 **633/764（82.85%）**，主入口 **54/55（98.18%）**。最终锁定、fmt、Clippy 严格、注释预算、冻结与 R0 差异检查退出 0。严格 Clippy 同时保留 Cargo manifest 四条原依赖提示。 LLVM（`logs/final-suite-coverage-tests.log`） · B 分母（`logs/final-suite-coverage.log`） · 整体分母（`logs/final-coverage-extra.log`） · 入口覆盖（`resume/final-suite-main-coverage.log`） · 域（`resume/final-domain.log`） · Clippy（`resume/final-suite-clippy.log`）

最终产品分支 `refactor/rp-B-merge`，工作树洁净，记录的测试进程均已退出。
