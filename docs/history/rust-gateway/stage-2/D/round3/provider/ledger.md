> 来源 `T/D/round3/provider/ledger.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/provider 第三轮审后退修台账

固定输入为 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。产品 `ab30d296b4db07835335ab18a09fae98ddf9e37d` 的直接父提交即固定输入。原 R0 为 `a97bd697550c1f79ef5fb9ee933c834252755772`，锁定 PY 为 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。冻结设施 `8929c17c5f9e5a9442e74ff32bd4d959374fddc0`。所有对照均为本轮执行。

| 本轮编号及原编号 | 入口与范围 | R0 与锁定 PY | 指定合流与新产品 | 处置与原件 |
| --- | --- | --- | --- | --- |
| D-provider-24，正 B6、架 B2、原 16 | 默认物理池 2000，公开 memory 会话、send、WS 前缀，真实上游 TCP | R0 首轮订阅 503 `session read projection is busy`，随后创建 503 `agent history live window capacity exhausted`，无上游调用。其他本轮 R0 跑次还见配置 I/O 容量 503。PY 2000/2000 真 socket 持有，异池先通，释放后第 2001 个完成 | 合流与最终同负载，各 2003 个预置会话/订阅全部成功。2000 个 socket 收到正文、上游阻挡不退；第 2001 个在公共 in-flight 中，异池独立完整响应，正常 EOF 释放一条后等待者首到并完成。另一个同池排队者取消时零出网，另一活跃请求取消时上游 EOF | 保持物理池代码及原上限。新增直接队列长度和取消后交接断言。`logs/{frozen-r0,frozen-py,frozen-base,final}-physical-default/run.log`、`logs/physical-audit.json` |
| D-provider-25，正 B6、架 B2/B7、原 15–16 | 显式 1、23、null、宽 `2^64`，Keep-Alive 淘汰和 idle | PY 显式 1 归还同一 socket 后等待者复用，23/100 等待并按总池数裁决闲置。宽值 2001 个 socket 持有时再成功一条。R0 23 号 socket 被复用，空闲约 9.7 秒即主动关；`2^64` 重载拒绝，旧路由仍在 | 最终显式 1/23/100 全部占满实测。23 的旧物理槽完成后 EOF，下一个用 socket 24。空闲 12 秒无主动 EOF，下一请求清理旧 socket 再拨号。宽值 `2^64` 2001 条仍挂时第 2002 条成功，宽值公开重载转到新路由 | 保持现有 `Some(u64)` 与超可表达连接空间对应的 `None` 接线。`logs/final-physical-{one,explicit23,null,wide}/`、`logs/{r0,py,base,final}-{pool23,idle,wide-connection-limit}/` |
| D-provider-26，正 B6、架 B2、原 18 | 101 个短附加响应头、Anthropic 完整/截断 EOF、重载、已有 401/429 及取消 | R0 101 头两次失败。锁定 PY 一次成功，截断失败保留原重试，旧代取消上游可见，新代走新路由 | 合流与最终 101 头一次成功；Anthropic 完整终态仍等 HTTP EOF，真截断两次后报错。热重载时旧挂流留在旧代，新请求进新代；取消触发旧上游 EOF。401 一次、429 两次和通知先于成功照旧 | 保留协议、分类、重试、代际和释放。`logs/{r0,py,base,final}-{response-headers,anthropic-eof,lifecycle}/` |
| D-provider-27，正 B10、架 B5/B7、C 正 S3 | 清理最后使用者已移除的 `TokenCount::storage_bytes`，本域和全包门禁 | R0 为原始行为参考。指定合流严格 Clippy 报 Provider 1 项及 B 9 项 dead code；合流的 Aside、Compaction 和 Steer 控制 Ping 失败已独立复现 | Provider 92/92，插桩 96/96，生产行 4445/4869（91.29%）。最终相同 Provider lint 消失。跨域全包及 Clippy 报告留交接。首轮全包 1152 过、4 败、5 忽略，记录命名空间 root 的权限假阳性并按普通用户真实 EACCES 补验 | 产品仅 Provider 数据定义与对应队列验证。`logs/base-clippy.log`、`logs/final-gates/`、`logs/coverage/`、`logs/base-agent-repros.log`、`logs/base-steer.log` |
