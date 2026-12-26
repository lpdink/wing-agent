> 来源 `T/Xdeep/global-aux/decisions.md`，原件第 1–15 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# S4 通用 aux 与标题分界

| 对象与生产路径 | 基线结果、处置与风险 |
| --- | --- |
| 普通 aux，`boundary/storage.rs::HistoryLog` → `storage/session.rs::Log` → `disk::{read_aux,write_aux}` | Rust 原 1000 层在磁盘读写共用。Python 锁定 `FileMessageLog` 读写 1500 层均成功，直接文件入口 9996 层数组加根可用，9997 层读清理、写失败且无文件。去除 1000 层和递归 serde，使用迭代解析、编码及 `OwnedDocument` 保存、克隆、搬移和释放。外部通用 aux 沿用实测 Python 文件根容器边界，内存原值独立，cutback 校验通用文件。128 KiB 冷线程和文件/内存分开验证。 Python 原生（`logs/python-aux.log`） · Rust 域测试（`logs/test-storage_.log`） |
| `pending_compact_apply`，`agent/history.rs::History::active` 及 `session/owner/operations/fork.rs::plan` | 同一 1500 层未知字段，R0/`44562e4b` resume 500；新冷开 200、保留证明原盘字节、回放只见两条已确认记录，`fork current` 排除 torn summary。两消费点共用借用的 `CompactionApplyGuard`，错误或缺失 candidate ID 使恢复失败，final ID 缺失、坏型或悬空都不确认该分支。 三端矩阵（`logs/guard-comparison.tsv`） · 新运行（`logs/guard-final-after.log`） |
| `pending_compact_write` 与 `pending_compact` | 写入 guard 是存在性栅栏，`discarded` 文本只用于识别原因，字段缺失沿用 `unconfirmed`。1500 层合法证据完成原退休路径，坏 JSON 保留并报告 500。候选仍用既有盘读边界、裸精确计数与浅字段，待确认回卷的副本以 `OwnedDocument` 保存。真实 130 层候选应用与 1500 层 metadata 冷开回归通过。 真实守卫（`logs/guard-final-after.log`） · 候选应用（`logs/regression-apply-pending.log`） · metadata 往返（`logs/regression-update-and-reopen.log`） |
| `owner_history_uncertain` / `owner_metadata_uncertain` | history 只读取 `confirmed_tip` 的 null 或非空文本，metadata guard 只判断存在。合法深 history 从 500 变为 200，但只公开确认尖端并拒绝修改；坏 tip 显式拒绝、原盘保留。metadata 冷开仍能读，修改仍被栅栏阻止。 实际分支与修改（`logs/guard-final-after.log`） |
| `owner_tool_settings`，`configuration.rs::{read,recover_tool_settings}` | 从受管原树借用解码工具列表、两个可选 ID 和有类型的 metadata patch。正确设置 intent 在确认流程收尾清理，坏已知形保留。修复前语法坏 intent 会作为普通 aux 删除并允许 resume；现按持久证明保留并返回 500。文件落盘/清理随同 SID 的 durable aux 目录同步，判断历史提醒是否已确认的逻辑沿用原流程。 坏形与坏语法（`logs/guard-comparison.tsv`） |
| `owner_inbox` 与该批其他 Rust 专用 durable guards | `owner_inbox` 是当前 Rust 的保留证明名，无生产 JSON 字段消费者。根对象存在性和损坏 fail-closed 保留。专用证明不套 Python 通用文件深度，迭代编解码实测通过 12000 层未知字段及真实坏 JSON；cutback 遇保存中的证明仍拒绝。存储 worker、SID 次序、代际、封印、目录同步及 OS 错误传播继续走原路径。 存储域（`logs/test-storage_.log`） |
| 9988 层空对象历史标题，`storage/scan.rs::snapshot_title` | 冻结输入 SHA `2c13795b7674762ae20496e691ee20d770cd0fc919edd0994394b7daf3e4a727`，Python 未插桩首轮 `shallow anchor`、后四轮 `legal history`，Rust 五轮均 `legal history`。诊断副跑在同一 worker `first_user_title → iter_all → parse_history_line → json.loads` 的可见调用链上，C 递归余量首轮 9989 并抛错，后续 9993 均解析成功。同文件 catalog 的 `_log_start` 是另外的路径。固定阈值无法产生两条结果，标题实现保持原样。 五轮对照（`logs/title-comparison.json`） · 调用栈与原生余量（`logs/title-python-stack/first.log`） |

Python 同盘检查只验证 `FileMessageLog` 对这些字节的读取和文件保留，Rust 专用的提交证明由 Rust 恢复含义决定。各案输入散列一致。 输入散列（`logs/guard-inputs.sha256`） · Python 结果（`logs/python-aux.log`）

所有权补项 `ff51ba31` 在 `HistoryLog::write_aux` 返回 future 前同步接管传入的裸 `Document`。过去仅在首次 poll 时包装，未 poll 直接取消仍可递归析构。新增回归在 128 KiB 冷线程创建 12000 层值并丢弃未 poll 的写入，随后确认文件或内存均没有该项。 最终测试状态（`logs/release-rust.status`）
