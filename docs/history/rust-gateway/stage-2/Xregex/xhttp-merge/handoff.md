> 来源 `T/Xregex/xhttp-merge/handoff.md`，原件第 1–11 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xregex / Xhttp 合并交付

合并提交 **`c58b3f7c5cd4e33dba4187e2e0917212b98e1c43`**，本地 `refactor/rp-Xregex`。有序亲本为 `3c00dfced1d7aa19ca6e5ea23520ac9762e46388` 和 `51992ecb51036ec18aa5f8d8ec176c1d7696992c`。真实 Git 合并仅在 Gateway manifest 与 Cargo.lock 冲突，手工解析同时保留 `socket2` 和 `stacker`，其余已审改动由 Git 自动合入。 亲本（`logs/parents.log`） · 冲突解析（`logs/remerge-diff.log`）

- Locked 构建、Provider 89 项、Bash 30 项、客户端 82 单测、11 契约和 3 文档测试、fmt、Clippy、diff 和注释预算通过。 门禁（`logs/gates.log`） · Provider（`logs/provider.log`） · Bash（`logs/bash.log`） · 客户端（`logs/client.log`）
- 隔离 Python 对照和合并版的公开 HTTP/WS 均通过宽头、热重载、Anthropic EOF、23 个连接、空闲复用、null 100、7 个解码场景、13 个 TLS/代理场景及 38 个 Bash 权限用例。 Python（`logs/wire-py.log`） · Rust（`logs/wire-r1.log`）
- 其他 542 个锁定包记录一致，三个非 Gateway crate 的独立依赖图和特性一致。联合构建的 `flate2` 采用 Xhttp 已审的 zlib-rs 特性，客户端 gzip 协商和解码回归通过。 依赖比对（`logs/client-dependencies.log`） · 联合 gzip（`logs/unified-client-gzip.log`）

原规模公开 2000 并发在 `/api/session/create` 复现既有历史容量 503，未到达 Provider 并发验收点。Provider 层真实 TCP 第 2001 请求等待用例通过。原 ReadImage 和配置跨域待决不在本次合并范围。 阻断原件（`logs/r1-pool-default.log`） · [机制与边界](decisions.md)

复现入口在 `verification`，实测二进制摘要在 `logs/gateway-sha256.log`。测试进程使用独立 PID、网络、HOME、WING_HOME 和会话目录。 [台账](ledger.md)
