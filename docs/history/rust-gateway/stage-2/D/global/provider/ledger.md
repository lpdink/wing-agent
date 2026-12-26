> 来源 `T/D/global/provider/ledger.md`，原件第 1–31 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 全局设置返修台账

| 身份 | 对象 |
| --- | --- |
| 原编号 | 全局架构 B2 第一条，设置与资源 I/O。B2 末段配置调用侧仅核实实际阻塞 |
| R0 | `a97bd697550c1f79ef5fb9ee933c834252755772` |
| 锁定 PY | `3969411147d84ad89946a90a1cc1a3e16a94dc95` |
| 冻结入场 | `44562e4b166291e3ea8d2415332e04e8a989cde8` |
| 产品提交 | `8019ac1affc8c8d1ad079a0e8b85b6707dfaf9f0` `fix(config): isolate synchronous configuration I/O` |
| 设施提交 | `43a0e58b91c0b84cd806074aea9eece5bca2eb76`，确切对象见 `logs/facility.sha` |

| 用例 | 原始记录与核验 |
| --- | --- |
| `config-read`、`config-skill`、`config-reload` | `logs/bound-{python,r0,frozen,fixed}-config-{read,skill,reload}/`。真实 HTTP，打开文件前后、真实 TID、默认池额外见证，公开读取内容及重载结果 |
| `config-save`、`config-fleet-save` | `logs/bound-{python,r0,frozen,fixed}-config-{save,fleet-save}/`。物理替换、原字节备份、两代两个连接真实回执、默认 Fleet 分层、409/200/500、跨 SID 与同 SID 后继 |
| `config-fleet` | `logs/bound-{python,r0,frozen,fixed}-config-fleet/`。正常手动 reload 前置和默认 Fleet 等待 |
| `config-close`、`config-restart` | `logs/bound-{python,r0,frozen,fixed}-config-{close,restart}/`。已开始保存断连，关闭及进程回收，同一配置路径重启、读回新版本和 Provider 回合 |
| 上轮有效断言 | 第二轮 `settings.py` 和 `run-settings` 逐字副本在 `facility/previous-settings/`。原式两连接、旧指纹、实际 EACCES、Provider 生效，见 `logs/previous-settings-fixed-sha/summary.json` |
| 产物身份与门禁 | `logs/{python,r0,frozen,fixed}-bound.sha`，每案 `command.txt`、`binary.sha256`、`wire.jsonl`、`exit.status`。原盘 `logs/delivery-{build,tests,clippy}.{log,status}`，格式见 `logs/{fmt,product-commit}.log`，diff/注释预算及自检见 `logs/delivery-static.log` |

## 保留的首败

- 初始夹具在禁用 Fleet 时用空列表作 `fleet.hosts`，而锁定两端需要 mapping。最早读 probe 未断言运行态，skill 和 reload 暴露了 503。首轮 `logs/{python,r0,frozen,fixed}-config-*` 保留。合格输入使用空 mapping，默认 Fleet 试样省略整个字段，并验证读取时不是 setup mode。
- 初版备份 C 闸只能拦 libc `rename`，Rust `tempfile` 经 rustix Linux raw 入口。其次把原 WS 欢迎帧误当成 `type: welcome`，信号中断也曾让夹具读屏障失败。保留 `*-valid`，改为实线 `client_id`、系统实际输入点、EINTR 继续读取。Rust 影子接线围绕原 `persist` 返回真实结果，PY 仍直测 libc。
- 新单测首轮未安装 runtime owner，真实保存成功但下游 reload 正确报无所有者。`logs/final-config-tests.log` 保留首败。复用现有 `TraceOwner` 后仍检查完整成功回执、精确备份以及额外默认任务未入场。
- 首个重启观察在 Rust 留有观测 `control.sock`，另有旧 stdout 地址被误复用的早期失败。保留 `*-gated` 和 `*-final`，只在已经回收旧进程后清除测试 socket 并重置观察器，生产配置和同一锁路径原样复读。未加产品重试。
- 早先旧脚本缺 `wing_probe`，`logs/previous-settings-fixed/` 保留。用本轮独立锁定 venv 后按旧脚本原断言完成。首次提交调用超时发生在格式钩子执行期间，后续正常钩子和英文提交通过。

- 绑定最终 Rust SHA 的归档启动首次从归档目录调用 Git 而失败，见 `logs/{fixed,frozen,r0}-bound-launch.log`。通过指定真实只读源仓取得相同 SHA 后重新构建，见对应 `*-bound-archive.log`。

四端共 32 项，独立复算证据 `logs/four-way-audit.log`。PY/返修的进展以及 R0/冻结的阻塞均按物理进入时刻与默认池放闸次序裁决。
