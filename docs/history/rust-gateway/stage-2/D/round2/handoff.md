> 来源 `T/D/round2/handoff.md`，原件第 1–37 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D 服务组交付与合并要求

本地 `refactor/rp-D` 交付 **`c8d85cc0ded818ab77f460deb45829c722764291`**。从 R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 起仅改 `crates/wing-gateway/src/{config,provider,services,tools}`。全部直接分支静息，工作树干净。**全局验收仍阻塞**。分域逐项判据和原始测量见 总表（`decisions.md`），直接 SID、原模型、派发时刻、各次合入与证据见 [台账](ledger.md)。

验证专用 `cbe0dc166ccb048c85589887904875161e325251` 在上述 D 之上实际合入 B `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`、C `4d9534c2b315c00529343730eea2c127db4f4007`。仅用于验收，Manager 应取 D 交付 SHA。验证设施独立库 `verify/verification` 最终 `7c4f6665bcbbdefd48058e3293c801c22e26f7c1`。详见 [终验报告](verify/handoff.md)、原始日志（`verify/final/logs`）、命令（`verify/verification/README.md`） 和 验证单审（`verify/review.md`）。

|门禁|D 交付|B/C 试合|
|---|---|---|
|构建、格式、diff、注释|通过|通过|
|Clippy|通过，另有既有 Cargo 依赖提示|10 项 dead code|
|全包库 / 入口|996 过 3 败 / 4 过|1099 过 2 败 4 忽略 / 4 过|
|D 单测|545 过，ReadImage 在 C 原存储排队处失败|546 全过，16 项同 SID 严格断言及真实内容回读均过|
|D Linux 生产行|28338/30260，93.65%|28234/30260，93.30%|

真实试合中，Wake 144 目标全为 `done/1`，73 个控制登记、24 组集中完成、三个 Ask 顺序和 30 个 stock 场景通过。远程 297 次突发回包全部正确落盘，第 17 项在前 16 项仍等待时到达。普通写与混合别名五轮、不同文件先完成、取消清理通过。Provider 真正文 17,825,792 字节重启后完全匹配。默认池持有 2000 时第 2001 等待，null 按 100，显式 1、宽正数与热重载正确。4096 个逻辑调用未结束时第 4097 个异 Provider 先完成。Fleet 六隧道 516 项仍挂在上游时第 517 项完成。终端跨 5.5 秒背压后完整交付 7 MiB 回放和 1012，进程退出 0。并行插桩记录过一次大 replay 订阅超时，同负载单独插桩通过。未实测 macOS PTY。

## 唯一整组双审与处置

审查对象 `b601787adb3258bf5029fb66f7e43a089d69e12d`。两位 〔执行身份〕 的 正确性（`correctness/report.md`） 和 架构（`arch/report.md`） 均要求返修。六个原 SID 追加修复并补测，没有复审。下表的正、架分别引用两份报告。各域 `review.md` 为单审，处置在各自 `handoff.md` 或 `review-disposition.md`。

|审查项|判定和实证|后续接线|
|---|---|---|
|正 B1|Wake（`wake/group-fixes.md`） 租约冲突逆序 H/B/A 已固定为 H/A/B，独立来源仍进展，三次记账。|保留同目标顺序、同触发器 claim、端点归档与回执。|
|正 B2、架 B5|工具（`tools/group-fixes.md`） 消除入场后解析重排。C 侧准备仍可在入场前逆序。真实 64 Todo 全落盘但仅 18/32、22/32 正确，PY 为 32/32。|C `agent/tools.rs` 在可挂起准备前登记顺位或确保按模型下标首次进入 D。保留准备并行、失败取消结算、同文件别名和无关文件并发。见工具有序及倒序两份夹具。|
|正 B3|两类上传保留声明长度预检，EOF 按当时配置裁决实际字节。升限 200、降限 400、断连清理均验。|已修。|
|正 B4|终端（`terminal/group-fixes.md`） 处理同批匹配 Pong、数据和 Close，停机排空实测通过。D 单独使用旧 B 的宽限仍退出 1。|试合 B 后退出 0。|
|正 B5、架 B3|配置（`config/group-fixes.md`） 与 Provider（`provider/group-fixes.md`） 接通正 u64 的连接数、单图限制和 Anthropic token 字段。69 字节图片按 68 及 69 精确分界。|跨 Cargo、B `RetryPolicy` 与 D 仍需无损承载 `2^64`，处理 `max_retries=4294967295` 和 `max_retry_delay=2147483648.0` 等已实测差异。保留真实时间与业务约束。|
|正 B6、架 B2|当前 Reqwest 会拒绝 101 个附加短头。显式 23 连接的闲置淘汰与上游早响应也有实测差异。|需专职 Cargo/HTTP 〔执行身份〕 处理保留 TLS、代理和错误分类的底层传输，按 h11 未完成事件字节、分阶段读写和物理连接进退实现。见 依赖证据（`provider/group-fixes.md`）。|
|正 B7、架 B3|终端、注册、Provider 未消费的深元数据可跳过并校验语法。实际消费字段、设置深 JSON、YAML 及共享 alias 仍有拒绝。|Cargo 与 B/C/D 需栈安全解析、精确值传递、共享 YAML 表示及保存再读的联合接线。|
|正 B8、架 B4|长字面和 lookaround 长度已解除，Bash 正则 256 KiB **仍在产品**。去掉覆盖后库默认 10 MiB 在同一合法模式也失败。|由专职 Cargo 〔执行身份〕 接入锁定 `regex-automata` 的无 NFA 容量门槛接口，沿用既有权限判定。正反例与非法模式见 实证（`tools/logs/group-clean-regex-engine.log`）。|
|正 B9、S4、架 B6|后台（`background/group-fixes.md`） 删除整批写期限和切片让行，保留真实 SQLite 等锁与五秒 flush。两轮饱和告警及半载恢复、坏行拆分、重启和见证回归通过。|**接线阻塞**。C 已有 `Storage.memory_reads`，D 独立基线缺该口。真合并后须连同 C 测试调用方一起改 Memory 与 Trace 读路由。锁写时 66 个 GET 先完成 0 个，释放后 66 个全成。Audit 仍需 C 专用 writer 和独立 witness，B 构造器和 D Ops 端口一起接入。具体构造器、角色和关停要求见后台清单。|
|正 B10、架 B5/B7|试合后多数链路已验证，原 D 仍受 R0 存储与入站限制。全包共同失败为 Aside 仍期待旧 256 KiB 拒绝及 Compaction 在消费 Retry 前错误等候。|C 更新原规模成功断言与真实 ACK 前屏障。合入 C 后 `TokenCount::storage_bytes` 最后一个用户 `agent/compact/mod.rs:194` 已消失，此时需删除该定义。另 9 项为 B `session/http/budget.rs`，见 Clippy（`verify/final/logs/final-integrated/clippy.log`）。最终全包重验。|
|正 S1|发布后不再用事务锁跨 Fleet 等待，B 可先落盘，原字节备份和有序一次通知均验。|保留发布互斥和代际。|
|架 B1、正 S2、架 S2|Fleet 保活、两端关闭、环境取值、非空早响应和取消已修。B 日志正常 FIFO、长行及 drain 在叠加验证。|仍有 32769 个重复头、极端 trailer、早写失败、WS 拒绝体解析及极端写背压下控制帧待核。B 线程启动失败 fallback 同样需核实。|
|正 S3、架 S1|锁定依赖实测同步路由仅四条 workspace，AnyIO 共享 40 与 Read 专有 4 保留。|隔离 PY 中 `asyncio.to_thread` 默认执行器实测 20。Glob、上传、会话列表等需跨组合根核对同池成员与生命周期，不可硬编码为统一额度。|

架 N1/N2 所列正确性同步和原策略保留，依据见逐项表。所有未决均交跨域集成处理，尤其不可通过恢复已删配额令失败消失。此次未改 Cargo、B、C 或旧树，未推送或开 PR。
