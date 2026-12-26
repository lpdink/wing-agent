> 来源 `T/D/round2/tools/decisions.md`，原件第 1–11 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D-tools 第二轮增量决策

唯一行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。对照为 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`、原始 D+B `9e39af82ff9666dd13209277ace1d085657c6ef0` 与本轮 `f1c1c7216983a0f317ce8fa03e3ebd0c5bf6f4e4`。原件保留。 [原验证判据](../verify/decisions.md) · [原验证交接](../verify/handoff.md)

| 原编号 | 路径、生命周期和依据 | R0 与合流原始版 | 本轮处置及验证 |
| --- | --- | --- | --- |
| D-r2-verify-5（D-terminal-22 的 workspace 邻接） | `/api/workspace/roots` → `RouteState::workspace_io` → `Host::spawn_io` 的 blocking 闭包。旧 `dirs-sys 0.5.0` 按 `_SC_GETPW_R_SIZE_MAX` 给当前 UID `getpwuid_r` 一次 scratch，ERANGE 也折成无 home。PY `gateway/workspace/service.py::roots` 通过 `os.path.expanduser` 和 `pwd.getpwuid` 接受该有效记录。 | 原实测与本轮 R0、D+B 均在启动后切换同 UID 〔本地编号〕,536 字节 GECOS 时只列 cwd。真实 libc 1024 字节 scratch 返回 ERANGE 34。 | 工作区 Unix fallback 复用 terminal `account_home(None)` 的可重入 NSS 解析，仅 ERANGE 扩展当次 lookup scratch。保持非空 HOME 优先、空账户路径省略、路径去重和现有 blocking 闭包及工位持有范围。改后 `home,cwd` 顺序与 PY 一致，真正无记录都只列 cwd。 修后原件（`logs/nss-fixed/summary.json`） |
| D-r2-verify-6（D-terminal-12/22） | 终端当前 UID 和具名共用 `getpwuid_r` / `getpwnam_r` 实现，工作区仅复用查询。原空结果及实际错误沿用终端调用方的映射。 | R0 长记录的省略、`~` 各 400，具名 200。D+B 三种均 200。 | 改后三种均 200，经 `/ws/term` 在真实 shell 执行 `pwd`，逐项与 home 对账，终端 PID 均已回收。真正缺当前账户仍为 Rust 400、PY 500，真实不存在的 cwd 都为 400。 [三端复现与四端原件](handoff.md) |
| D-r2-verify-5（D-config-21、B 启动邻接） | `platform/gateway.rs::run_native` → `config::boot` 的 `dirs::home_dir`。另有 `platform/startup.rs::resolve_paths` 调用同依赖。 | 默认和绝对 WING_HOME 两路仍在监听前退出 1，PY 两路正常启动。 | 修后仍可复现两路冷启动阻塞，需配置启动接线，平台相邻入口归 B。运行中用短记录启动后切换，单独验证本域。 修后冷启原件（`logs/nss-fixed/startup-long-default-gateway.log`） |

四端都在无 HOME、短记录、长记录及实际缺记录下验证 HTTP roots 200、非空绝对路径正文、ENOENT 404 和 EACCES 403。假上游和失败 SSH 使用上一轮同版夹具，保留 502 和回收断言。`account_home` 把非 ERANGE 的 NSS 查找失败按原有方式留为空值。真实 NSS 后端传输故障及非 Linux 动态表现未注入。
