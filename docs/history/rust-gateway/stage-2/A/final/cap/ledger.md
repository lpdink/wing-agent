> 来源 `T/A/final/cap/ledger.md`，原件第 1–7 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A1 新冻结 R1 容量执行台账

执行 SID `〔会话标识〕`，直接上级 `〔会话标识〕`。本轮独占验证基准为 R1 `31ea7c1a3ac8925d909410f771b036c8ea5c6e8f`。独立树分别为 `rp-A-f1`、`rp-A-f1-p`、`rp-A-f1-0`、`rp-A-f1-g`。材料根为 `A/final/cap`。 建树收据（`setup/worktrees.log`）

- 2026-12-26 10:43 +08:00 收到新冻结批，读取全局规则、A/r4、组交接及 A1 原正式、补采、双审退修交接。建新 PY、R0、Go 树，显式 `WING_WORKTREE_ROOT`。旧材料只读，原设施通过 Git archive 绑定。 输入逐文件验字节（`setup/source-bindings.log`）
- 10:44 构建原捕包 C 源。第一次编译命令遗漏 `-lpcap`，在开跑前补齐链接参数。清空环境后 `uv` 未找到 3.12，保留首败并显式指向锁定的 CPython 3.12，再执行离线锁定安装。四版使用新检出和新产物，旧缓存只作独立写时复制的构建输入。 构建命令（`observer/build-series`） · Python 首次（`build/py-first.log`） · Python 锁定安装（`build/py.log`） · 捕包构建（`setup/capture-build-command.txt`）
- 10:44–10:49 冻结外部运行入口、快采、锁绑定和订正后读取口径。私有 PID、网络、挂载、IPC 及 UTS 命名空间，运行目录挂载为私有 `〔本地路径〕` 短路径，真实分支和二进制使用绝对路径。测试子树 FD 16384/16384。先在已知 ELF 验证符号和段定位，再在当批新 ELF 验证、记录对应指令和摘要。 环境（`setup/start-environment.txt`） · 隔离（`setup/isolation.log`） · 终态合成回归（`setup/keyed-regression.log`）
