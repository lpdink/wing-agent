> 来源 `T/C/entry/global-disposition.md`，原件第 1–9 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C-entry 全局正确性处置

| 原编号 | 验收判据 | 提交 | PY | R0 | 冻结 | 修后 |
|---|---|---|---|---|---|---|
| S6 | 合法普通输入经公开 HTTP/WS 在实际 metadata staging `fsync` 返回 EIO 时先选取 `delivered`，HTTP 如实失败且不入箱。title 与互动时间保留。原 RID 可重发，成功只执行和持久一次，重复请求拒绝。 | `9f1841587b42a8ba45a0fe5462bd7d081ce097df` | `39694111`，`delivered` 1、HTTP 500、故障 Provider 0、重发 200、重复 400 | `a97bd697`，`delivered` 0、503、0、200、400 | `44562e4b`，`delivered` 0、503、0、200、400 | `delivered` 1、503、0、200、400 |

S6 的普通 `delivered` 语义已对齐。修后以同 SID gate 与 RID claim 覆盖保存、真实错误和原有回滚，合法 metadata ACK 之后才入箱。取消、已知不可用和重复认领均有验证。Python 入队先于实际 `fsync`，客户端本次在释放之后收到。修后客户端本次在 `fsync` 入闸之前收到，writer 独立消费发布顺位。[判据原件](../../global/correctness-report.md) · 正式矩阵（`global-s6/matrix.json`） · [交付证据](global-s6/report.md)

余差是 Python 的普通 `EIO` 返回 500，而 Rust 保留 503。定向 Ask 的 `EIO` 在 PY 返回 500 并保留 waiter，Rust 返回 200 并完成答复且记录真实保存失败。内部 Wake 的失败 `delivered` 只在 PY 可见；四端均持久失败且无目标执行，健康 Wake 均完成一次并记账。Rust 的 HTTP 映射、定向 Ask 与内部 Wake 沿用各自的既有语义。整体合流的全包与插桩由原验证者负责。[Ask 与 Wake](global-s6/report.md)
