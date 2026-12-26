> 来源 `T/Xhttp/integration-137e319/ledger.md`，原件第 1–6 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xhttp D 合并台账

- 工作树由 `51992ecb51036ec18aa5f8d8ec176c1d7696992c` 快进至 `14ebaec0f1e65fd260a773cb4493f4b67b59de97`，快进前后均干净。
- `git merge --no-ff --no-commit 137e319be999f329ca937ac1add695c2512c9726` 仅冲突 `provider/transport.rs`。两份父提交依原顺序保留。
- 首轮测试中，2000 次模拟领用耗尽一轮 Tokio 协作预算，续一轮即能授予的独立池被单次轮询断言误判。保持队首取消、并发授予和代际独立断言，只在该断言内隔离测试任务的协作预算。合并提交修正为 `907b1ba9d057f17a6affe867d8a304af729bbb7d`，重新核验双亲及工作树。
- 原 Reviewer 已于前一轮收口。本轮沿用原审查，执行合并、复验和交接。
