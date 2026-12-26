> 来源 `T/D/round2/tools/handoff.md`，原件第 1–20 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D-tools 第二轮交接

产品提交 `f1c1c7216983a0f317ce8fa03e3ebd0c5bf6f4e4`，直接父 `9e39af82ff9666dd13209277ace1d085657c6ef0`。冻结验证设施 `f96427d243aa5a78f62d2a965f2716ce02a53884`。对应原 **D-r2-verify-5/6、D-terminal-12/22、D-config-21** 的 workspace 邻接项。 [决策表](decisions.md) · [台账](ledger.md) · 命令（`verification/README.md`）

无 HOME 的网关先用同 UID 的 4 字节 GECOS 启动，监听并通过 Settings 配置核对后写入 65,536 字节有效记录。真实 libc 的 1024 字节 `getpwuid_r` scratch 得 ERANGE 34，`pwd.getpwuid` 能读完整记录。workspace 的 Unix home 解析沿用现有终端 NSS lookup，ERANGE 时扩大当次 scratch，在原 `workspace_io` blocking 作业内完成。保留非空 HOME 优先、非 Unix fallback、实际根目录检查、路径去重、真实 NSS 不可解析时省略 home 的口径。终端仅调整工具域内符号可见性。

| 新实跑 | 长记录冷启动（默认 / 绝对 WING_HOME） | 运行中换长记录后 roots | 实际 PTY 的省略 / `~` / 具名 |
| --- | --- | --- | --- |
| PY `39694111` | 监听 / 监听 | `home,cwd` | 200 / 200 / 200，均为正确 home |
| R0 `a97bd697` | 退出 1 / 退出 1 | `cwd` | 400 / 400 / 200，具名 cwd 正确 |
| 原 D+B `9e39af82` | 退出 1 / 退出 1 | `cwd` | 200 / 200 / 200，均为正确 home |
| 修后 `f1c1c721` | 退出 1 / 退出 1 | `home,cwd` | 200 / 200 / 200，均为正确 home |

四端结果逐项断言并退出 0。实际移除当前 UID 后，四端 roots 均只列 cwd。所有运行中阶段均逐字节核对绝对路径正文，真实缺失 stat 为 404、禁穿越目录 stat 为 403。真实 PTY `pwd` 通过 WS 核对，并验证关闭后 PID 消失。原夹具用假 SSH 与同命名空间上游验证相邻路径及回收。 PY（`logs/nss-py/summary.json`） · R0（`logs/nss-r0/summary.json`） · D+B（`logs/nss-db/summary.json`） · 修后（`logs/nss-fixed/summary.json`）

两种长记录冷启动仍在 `config::boot` 报 `user home directory is unavailable`。启动路径待原配置分工处理，B `platform::resolve_paths` 的独立调用仍由 B 核对。真正缺用户时终端的既有 PY 500 / Rust 400 差异继续单列。工作区判断无 SID，本场景不引入会话归属行为。 [原始验证](../verify/handoff.md)

## 原门禁

`/usr/bin/cargo.arch-1.100.1` 使用 jobs 2 和本轮独占 build/target。`build --locked`、fmt、`clippy --locked --all-targets -- -D warnings`、相对合流父提交 diff 和注释均通过。`test --locked -p wing-gateway tools::` 为 **174 过、1 败**。唯一失败是 C 尚未合入时同 SID 的 `read_image_uses_generation_bound_s2_file_store`，报 `storage queue is full`。workspace HTTP 与终端现有断言通过。产品 ELF 哈希 `3c9d9e6cc839ce68193e8a16aeea966df21558e296f2f103a3799bb74a50b7a1`，门禁构建与验证副本一致。 标准门禁（`logs/checks.log`） · 工具原始输出（`logs/checks.v8KZGpY7/tools.log`） · 产品 ELF 绑定（`logs/nss-fixed/gateway.sha256`）
