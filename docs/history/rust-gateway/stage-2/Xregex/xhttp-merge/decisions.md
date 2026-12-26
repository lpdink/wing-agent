> 来源 `T/Xregex/xhttp-merge/decisions.md`，原件第 1–9 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# 合并决策

| 机制 | 处置 | 证据 |
|---|---|---|
| Gateway 直接依赖 | 合并两侧清单，唯一重叠冲突位置同时保留 Xhttp 的 `socket2` 和 Xregex 的 `stacker`，按原排序 | `logs/remerge-diff.log`、`logs/manifests.log` |
| 锁定图 | Gateway 依赖 entry 为精确并集，其余 542 个锁定包记录相同。客户端及其他 crate 文件相对第一亲本无差异 | `logs/manifests.log`、`logs/client-dependencies.log` |
| 客户端构建 | Linux 单 crate 正常、构建和开发依赖图及特性逐项一致。联合构建共享 `flate2 1.1.11` 得到 Xhttp 已审的 `any_zlib` 和 `zlib-rs`。独立客户端全测和联合构建 gzip 实际 HTTP 回归通过 | `logs/client.log`、`logs/unified-client-gzip.log` |
| 已审执行链 | Xhttp 的 Provider 实现逐文件与第二亲本一致。Bash 实现沿第一亲本。手工合并不触及同步、鉴权、错误处理或业务超时 | `logs/staged-paths.log`、`logs/remerge-diff.log`、`logs/wire-r1.log` |
| 跨组已知阻断 | 原规模公开 2000/2001 用例在会话创建返回既有历史容量 503，Provider 层真实 TCP 2000/2001 测试通过。旧 ReadImage 和相邻组的数值接线仍留原归属 | `logs/r1-pool-default.log`、`logs/provider.log`、上游两组交付 |
