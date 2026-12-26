> 来源 `T/D/round2/provider/ledger.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/provider 第二轮退修台账

产品起点 `9e39af82ff9666dd13209277ace1d085657c6ef0`（D+B，无 C）。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。以下为本轮新测，前轮台账和原件分别保存在 `D/provider`、`D/config` 及 `D/round2/verify`。

| 本轮编号及原编号 | 入口和判据 | R0 与合流实测 | PY 与候选实测 | 交付状态 |
| --- | --- | --- | --- | --- |
| D-provider-19，正 B5、原 18 | `RetryPolicy`，Transport 重试，Agent notice。缺省 10/180，null 校验，真 429、取消、丢弃稿与 ACK | 默认首退避 3 秒，显式 .125 秒有效。负退避通知为 0，负次数仍出网一次。4294967295 次及 2147483648.0 秒配置在 Provider 准备阶段失败，绑定不一致的新会话收到 409 | 默认、显式 .125、负退避 -.75、零及负次数皆对齐。4294967295 次预算真 429 后完成第二次请求。`u64::MAX` 通知精确，3 秒首退避内取消后只有一次调用，另 SID 成功。Python 指数 41、1023、1024 与 Rust 单测对齐 | `u64` 预算交付。大于 `u64` 的正整数及旧客户端 `i64` notice 表示待接，见 decisions。`logs/frozen-provider-*/run.log`、`logs/gate-retry.log` |
| D-provider-20，正 B5、架 B3、原 15 | `max_connections`、`image_max_bytes`、`max_tokens` 的设置、冷盘重读与真实上游 | R0 的正 `i64::MAX` 过 schema 后撞信号量上限。D+B 接到 `u64::MAX`，拒 `2^64`。R0 对 `2^63` 等有更早字段拒绝 | `2^64` 与 `2^128+123` 连接设置原数值回读、保存、重载、备份，Anthropic 收到精确整数。`image_max_bytes=1` 给占位，`2^64` 发实际 PNG。默认连接 2000、null 100、显式容量同步仍有 Provider 原断言 | 已交付具名字段。设置/上游业务值精度对照见 `logs/frozen-provider-*/run.log` 和 `logs/gate-config.log`。任意 freeform 字段见 21 |
| D-provider-21，正 B7、架 B3/B7、原 17 | `extra_body.custom_nested` 的 135 层 JSON/YAML，六级十引用 YAML DAG，实际使用的 freeform 整数 | R0、D+B 的 JSON 保存、YAML 重载和 alias 重载拒绝，旧代上游继续响应。`extra_body.custom_integer=18446744073709551617` 保存后发出 `1.8446744073709552e+19` | PY 三种深值照常出网，freeform 整数精确。候选在共享值边界复现 R0/D+B 差异。未知深字段的完整语法校验及忽略路径仍通过 | 共享表示待接。具体输入、依赖和影响见 decisions、`logs/frozen-provider-*/run.log` |
| D-provider-22，D 正 S1、D-r2-verify-4 | 设置写、备份、指纹冲突、两具名 WS 顺序通知、实际写失败、取消结算 | R0、D+B 两次发布和备份、两连接各两条通知一致。409、校验拒绝、真实 EACCES 均保留磁盘与备份 | PY、候选复验相同。非法磁盘配置拒绝后，同 SID 和另一个 SID 均由旧上游完成真实请求。候选真实 TCP 断连结算、跨线程发布以及有序通知用例通过 | 已验证。`logs/frozen-settings-*/`、`logs/frozen-provider-*/run.log`、`logs/gate-config.log` |
| D-provider-23，D-config-21、D-terminal-22、D-r2-verify-5 | CLI 正常启动，当前 UID、无 HOME、65,536 字节 NSS GECOS | 私有 passwd 上 1024 字节 `getpwuid_r` 真 ERANGE。R0、D+B 默认和绝对 WING_HOME 均退出 1 | PY、候选两种启动均返回有效 settings 及声明模型，真正无当前 UID 记录时均退出 1。进程已回收 | `config::boot` 已交付。平台另入口和 workspace roots 见 decisions。`logs/frozen-nss-*/summary.json` |

命令、输入版本及二进制哈希保存在每个冻结对照目录。候选正式门禁使用 `CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0`，测试以独占的 `verification/run-isolated` 启动，完整命令见 handoff。`logs/gate-*` 保存每项退出码和原输出。
