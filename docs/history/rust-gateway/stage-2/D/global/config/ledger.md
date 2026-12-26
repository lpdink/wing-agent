> 来源 `T/D/global/config/ledger.md`，原件第 1–9 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# config/Fleet 全局审后台账

原直属 config 〔执行身份〕 `〔会话标识〕`，本地 `rp-D-config`，冻结入场 `44562e4b166291e3ea8d2415332e04e8a989cde8`。产品写区限普通 `http.rs`、`headers/response.rs` 与 Fleet 同域测试。验证写区限此目录。收到已完成的唯一双审，未再派、复审或往外发送。

- 读取唯一双审、任务原件和 A/D 交接，核对 D 第四批、Fleet 第五批、早期 limits 及 C phase2 归属。PY 使用锁定源码与 venv；R0 与冻结 ELF 从第五批身份档案复制进本轮，实际文件 digest 见 `logs/binaries.sha256`。设施从第五批独立 Git 库 `05567bb748c7b5145ddc3cfe542c7192654ada44` 全量复制，本轮提交见 `logs/verification.sha`。`verified`、`regression` 的每个实际网关目录自带命令、SHA、状态与 stderr。
- 原样保存首轮 `wire-first/`。先发现旧 `head-upgrade` 的 profile 分支错误预期返修仍 echo、R0 拒绝合法折行、异名混入下游 `Vary` 以及写故障文件信号与 FIN 的读取竞速。`wire-gates/` 换 FIFO 见证，再发现某些 PY 完整故障通过其他 close 路径关闭，`wire-final/` 的 `global-write-shutdown` 留有一次未观察到 interpose `close` 的首败。最终 PY 的失败后 refresh 直接检查真实 fd inode，关停以已验进程和 SSH 物理退出为闸。`logs/fault-compile-first.log` 保留 GCC 默认方言对旧 `ATOMIC_VAR_INIT` 的失败。
- 新写故障夹具的 marker 只在实际网关 PID 的回环写入触发；C `shutdown` 之后直接调用内核 `send` 并验证 errno EPIPE。独立 HTTPcore 控制保留同 socket 读侧，断言不上送 marker 和后续 upload 数据。每组独占进程、PID/network/mount、短 tmpfs `〔本地路径〕`、HOME/WING_HOME 和假数据，关闭后核实 SSH 进程与 control 文件。确认媒体、WS 环境及外域用原交接。
- 初始修复的配置域 109 项通过，严格 Clippy 通过；随后加满表 CL 检查，最终门禁另存 `final-gates/`。`verification/run-local-gates.sh` 记录 `--locked --jobs 2` 命令、状态和原始日志。整体包与生产覆盖由组合树统一重验。
- 最终产品 `3a90a53c6a0081ac206b7368aed44e9813553ed5`，独立设施 `a0c8c2b28e4c328f72fd77b6fd5ccb8db8879d51`。锁定 build、配置域 109/109、严格 Clippy、fmt、diff、注释和提交钩子通过。Clippy 有四项原 Cargo manifest 警告。`verified/` 60 个四端现场、`regression-reference/` 27 个大头边界参考现场、`regression/` 24 个返修回归全部退出 0；各次所用设施 SHA 与实际 ELF digest 汇总在 `logs/matrix.tsv`。前 72 个参考实例使用设施 `18538df3e271047afbc5b4c22717e85eb08a17d6`，最终增量只增加批量运行器，用例与断言保持相同。两个树干净、自己的探针与 SSH 均退出。
