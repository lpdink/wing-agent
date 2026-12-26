> 来源 `T/C/join/phase3/mechanism.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# C/join phase3 · Live::save 的 metadata 持久化顺序

范围为原 C 正 B1 的 1024/1025 steer 高水位与 C-S09 的 file-backed metadata 交易。直接对照是 `d614cd81f22a50078d127a76540f1d6036296096`，已包含 entry 的 Ping 和有序 ACK 修订。前序 D 正 B10 等阶段二证据仍在原路径。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 与 R0 `a97bd697550c1f79ef5fb9ee933c834252755772` 本轮只读源码对照。源码摘录（`comparison-sources.log`） · [entry 原证据](../../entry/phase3/report.md)

`session/owner/live.rs::Live::save` 等 `Storage::file.save_metadata`，`storage/session.rs::{save_metadata,Capability::run,Store::at}` 持同 SID lane，在现有的 storage blocking job 内执行 `metadata::save`。两份已存在的本地 metadata 交易对应的原路径为数据临时文件 fsync、proof 临时文件 fsync、发布 proof 及目录 fsync、替换 metadata 及目录 fsync、移除 proof 及目录 fsync。PY `session/session.py:1455–1501` 每条输入刷新 `last_interaction`，`store/file.py:688–702` 调 `common/fs.py:60–100` 按文件 fsync + replace 发布。Rust 的额外 proof 在部分失败后根据旧／新文件身份及校验恢复，且由离线 cutback 拒绝未结算的历史状态。

两个临时文件各自写入既有目标权限对应的完整字节。proof 根据实际已创建的数据临时文件 inode 及已有字节摘要生成，所以可在文件内容和权限设置结束后准备，与数据文件的物理 fsync 相互独立。storage job 启动一个有作用域的同步线程，让数据 fsync 与 proof fsync 重叠，并在原 job 内收齐两端。两者有一项返回错误时仍等待物理工作完成并保留 OS 错误，若两项均失败时优先原数据侧错误。准备 proof 失败时数据同步及旧切面检查仍以原顺序结算。线程创建真实失败直接按存储 IO 错误返回。两侧同步完成后，重新验证目录身份和旧 metadata inode/内容，并检查两个临时名称仍绑定已同步的文件版本。已有 proof 的名称不被覆盖。若临时文件改绑到外部文件，出错清理不移除该外部条目。此后按原次序执行 proof 目录屏障、metadata 替换后的目录屏障、清除 proof 后的目录屏障。第一笔发布和已被显式 move receipt 防护的写路径仍走原分支。

元数据准备成功后原有 `ReadCut` 可见性依旧由同一 lane、目录身份、history 版本与旧／新 image 决定。目录或旧目标在两端落盘后被外部替换时，测试确认不会发 proof，也不覆盖替换内容。原有 path-based 检查与重命名仍然是分开的系统调用。产品依赖同 SID gate 对本进程写入串行，并依赖 offline cutback 的停机独占约定。此次新增验证覆盖 fsync 等待窗口内的替换，没有改变动态目录竞争或 history 机制。提交（`product-commit.log`）

新增定向断言分别验证双阶段 fsync 的真实同步错误 EINVAL，真实创建失败 `NotADirectory`，竞争 proof 的 EEXIST 和保留原件，旧 metadata 相同内容不同 inode，临时内容变动、临时 proof 相同内容换 inode及目录改绑。真实存储 lane 用闸卡住一侧同步，另一侧已经真实 fsync；写入接收后取消仍等物理结算，同 SID 后来者按原取消语义退出，归档在事务之后才生效，恢复读回同一版本。既有冷恢复分别持有可验证的旧与新 image，坏 proof 保留，真实离线 cutback 在 proof 未结算时拒绝并保留其字节，在结算关闭后通过。

本轮代码改动以前读取了 entry 的 `storage-parallel-diagnostic.patch` 及采样，交付在同属地实现后同步身份复核、竞争 proof 防护和回归。最初一轮定点编译记录了错误类型推断故障，已修正。随后四项已过，创建失败的测试最初直接断言外层 raw errno，锁定 `tempfile` 用 `PathError` 包装该错误。现在按保留下来的 `io::ErrorKind::NotADirectory` 断言，直接 fsync 的 EINVAL 仍核对 raw errno。初次编译（`logs/candidate-metadata.log`） · 中间定向结果（`logs/candidate-metadata-fixed.log`）
