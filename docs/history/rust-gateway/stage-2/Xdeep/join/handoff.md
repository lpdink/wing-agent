> 来源 `T/Xdeep/join/handoff.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# Xdeep × Xvalues 合并交付

`09fe92d1e39d0917c7b4b3a5ec57fda0908bebaa` 位于 `refactor/rp-Xdeep-join`。第一亲 `011d0486e86fad0c5b9be2613fd4554b2e8b5c2d`，第二亲 `8880f9c682ba65da4f6e0054498d9d2b2be0a92d`，Xvalues `df8219e3397586fa6dfcd81918cce5a7042c2c3e` 为祖先。三处冲突收口在 JSON 入口和 WS 编码。 父链（`merge.sha`）

- OpenAI 和 Anthropic 的同一请求保留配置扩展里的宽整数，以及已落盘工具实参中 1100 层、`18446744073709551617` 的精确值。两侧 251 层回切成功且能冷开，252 层回切原子拒绝。HTTP/WS 帧回归、14 案 catalog、归档恢复、单次 fsync EIO 后同连接的健康提交、设置保存回读与备份通过。 组合请求（`logs/combined.status`） · 深历史与存储（`logs/real.status`） · 同注入器 EIO（`logs/eio-listen.status`）
- 真实 429 的 `max_attempts=18446744073709551616` 经 WS 原样发送；非有限延时、取消后同/跨 SID、旧接收器和旧 CLI 的 text/result/done 均通过。旧接收器在 Python 与 Rust 两边的宽 Notice / 负无限 Notice 会被旧类型过滤。 设置和旧客户端（`logs/values-final.status`） · 旧客户端实际帧（`logs/notice-final-candidate.log`） · 取消后继请求（`logs/cancel-final-candidate.log`）
- 锁定 build、fmt、严格 Clippy、注释预算和两亲的 diff check 通过。严格 Clippy 仍报告 Cargo manifest 的四个 unused dependency warning。主要域测试与 CLI 入口 4 项通过。合并点未插桩全包 1181 过、2 失败、5 忽略。steer 在第一亲独立全包复现；两条回放测试单跑和 HTTP 域全过，第一次大回放在普通和插桩全包失败，另一条只在插桩全包失败。相对两亲增量分别 93.1%、92.1%。 [构建与域统计](ledger.md) · 严格 Clippy（`logs/clippy-strict.log`） · 全包（`logs/full-suite.log`） · 第一亲（`logs/control-suite.log`） · 单跑（`logs/targeted.status`）
- 剩余边界是 130 层 `pending_compact` 冷开被 Rust 删除、1000 层数组随根对象进入 metadata 后 Rust 恢复 500、OpenAI 和 Anthropic 增量生成工具的 140 层及宽整数拒绝，以及 9988 层空对象的 Python 首轮/热态标题差异。前两类需要贯通 aux/metadata 的受管所有权与编解码，生成工具还需贯通 Agent 事件、工具类型检查和宿主 WS。Python 对 1100 层新工具增量自身有后续 Pydantic 原生失败，与已落盘历史联读是不同入口。 [最小复现与机制](decisions.md)

验收和合并均驻留独占树及本组证据目录。分支目前干净，原工作树和证据仅用于只读参考。无新审、push 或 PR。
