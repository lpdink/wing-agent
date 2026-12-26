> 来源 `T/Xdeep/repair-storage/decisions.md`，原件第 1–15 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# 深层存储返修逐项机制

| Rust 执行链 | 旧行为与 Python 证据 | 处置及仍有边界 |
| --- | --- | --- |
| `storage/disk.rs::read_aux` → `storage/json.rs::decode_pending` → `agent/compact/mod.rs::decode_candidate` | R0 及 `09fe92d1` 的逐成员 serde 递归限制把含 130 层扩展的合法候选当坏件清理。Python 冷恢复继续使用该候选。实测 9985 层数组保留，9986 层和 40000 层清理。 | 按真实恢复入口测得的 Python 根容器口径 9986 扫描并迭代构建整个文件。`OwnedDocument` 迭代释放，只有浅字段交给现有 Candidate 反序列化。既有精确计数解码继续校验原生数字，拒绝从磁盘伪造内部标记。缺失、语法错、格式错、空值继续按现有分支处理。 三端实测（`logs/depth-comparison.tsv`） · 应用原件（`logs/confirmed-apply-after.log`） |
| `storage/session.rs::write_aux` → `disk::write_aux` → `storage/json.rs::encode_pending` | 原文件 writer 共用 1000 层检查和递归展开。Python `FileMessageLog.write_aux` 以 JSON 写入提供的扩展；实际候选恢复只读取约定字段。 | 写入持有者只在存储 worker 中使用，取消和早退迭代释放。深扩展在文件上完整编码，实际冷开返回浅恢复字段。保留原可见原子替换、目录 fsync、辅助提交锁、封印和回卷顺序。现有内存 pending 只留恢复使用的字段。 锁定存储套件（`logs/storage-final.log`） |
| `storage/{disk,session/{metadata,publication,archive_index}}.rs` → owner metadata | 旧合并点 1000/1100 层数组随根对象进入 metadata 后 resume 和 list 返回 500。Python 保存同样文件，已知字段可读。首轮列表和先 resume 两条路径中实测 9993 层数组可读，9994 和 40000 层使用空 metadata 回退，读取时原文件保留。 | 完整 UTF‑8 JSON 文件先扫描、迭代构建；恢复只放行安全的标量和固定层数的元数据结构。未知深字段只在显式模型重写时移除。`creation` 保留初始化快照。已知字段含不合法容器时整份回退，坏 `tag_meta` 记录逐条过滤。沿用现有纯标量转换和 Rust 上层字段访问，Python 的全部标量 Pydantic 转换组合未纳入此次返修。 往返（`logs/update-and-reopen-after.log`） · 先恢复（`logs/resume-first-after.log`） · Python 已知坏字段（`logs/invalid-known-py.log`） |
| `storage/session/{metadata,publication}.rs`、`storage/cutback.rs` | Python 对两类文件有各自的原生读取分界。离线回切还须验证提交证明、档案状态、真实路径与 OS 错误。 | 旧新图像 ID/摘要用文件原字节验证，投影只发生在读取侧。回切按文件种类校验实际可用的根容器深度、UTF‑8、JSON 语法；原确认、同步、撤销和锁路径沿用。 回切、损坏与双图像单测（`logs/storage-final.log`） |
| 范围外边界 | 通用 aux 包括独立恢复 guard，以及 Provider 新生成工具输入与 9988 层空对象冷暖标题。 | 本轮定向修改 `pending_compact` 与 metadata 文件，其他路径的历史证据留在上一份单独决策表。 |

Python 深度还受调用入口和 CPython 的执行状态影响。当前两处读侧值由锁定解释器的实网关矩阵取得，约束与 Python 的读侧处理一致。未推断其他 aux、不同启动链或解释器版本的分界。

冷归档重建单独经 Python `_scan_archive_dirs`，数组 9991 层可读，9992/9993 层转标题回退。初版修复在该两案仍采用 live 的标题，追加提交让 `ArchiveFiles::project` 使用实测根容器 9992。已有归档索引快照和归档时间核验顺序沿用原路径。 Python 冷归档（`logs/archive-boundary-py.log`） · 归档差值复现（`logs/archive-boundary-after.log`） · 最终归档（`logs/release-archive-boundary.log`） · 对象和空叶子（`logs/shape-comparison.log`）

直接调用锁定 Python `FileMessageLog.write_aux`，9996 层数组加根对象成功落盘，9997 层数组抛原生 `RecursionError` 且没有新文件。当前 pending 文件编码复用已合入的 9997 根容器口径。 独立 Python 写入证据（`logs/python-aux-write.log`）
