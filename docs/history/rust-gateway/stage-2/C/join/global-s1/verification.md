> 来源 `T/C/join/global-s1/verification.md`，原件第 1–40 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 全局正 S1 · 四端真实 API 与原盘门禁

交付 `9d338ee836c9934f4d8b949470152c6c3e3a6fc6`，直接父 `44562e4b166291e3ea8d2415332e04e8a989cde8`。原执行 SID `〔会话标识〕`，直接父 SID `〔会话标识〕`，UID `〔本地编号〕`，模型 `codex/〔执行身份〕`，工作树 `rp-C-merge`。工具 Bash、Edit、Git、Cargo/rustc、Clippy、Rustfmt、CC、Python、addr2line、Bwrap。系统原默认 `done,ask` 保留，无派发、复审或主动通知。提交（`product-commit.log`） · 身份与版本（`logs/identity.log`）

冻结设施独立头 `7c9b42a0d1b81ec1c03b54bf56e4912f7f3479fd`，实际 Rust 版本按相应对象锁定构建，R0 与 PY 的源码只由 Git 对象导出到本阶段独占证据目录。私有 PID、net、loopback、只读宿主根、遮蔽 `~/.wing`、空有效 capabilities、独立 HOME/WING_HOME/TMPDIR/会话根、随机端口、jobs 2，跨版本只用合成明文历史。存储及 API 样本均在 Btrfs/NVMe `/dev/nvme0n1p5` 原盘。Python 使用锁定 CPython、uvloop、Uvicorn、FastAPI 和导出 PY 源码。外部 PY 启动器只在原 Uvicorn startup 完成后报告实际监听端口，并核实 HttpToolsProtocol。隔离（`logs/isolation.log`） · 锁定版本（`logs/python-versions.log`） · [源码与判据](mechanism.md)

探针的 `open`/`open64` 拦截器仅对预约到的真实会话文件开放闸门，使用 Unix socket 告知 PID/TID/线程名并等待单次释放。HTTP 请求完成后在网关尚活着时从 `/proc/PID/task` 核对 TID，未以 SIGTERM 清空作为回收证据。修后用短限时读取 `/proc` 观察 TID 消失，该读取不改变应用工作及释放顺序。故障探针将该隔离目标进程的 `RLIMIT_NPROC` 软值暂设 0，拦截 `pthread_create` 时调用真实 libc，记录真实 errno 与调用栈，再恢复原值。通过无请求体 `/api/session/status` 首先到 storage canonical lookup。先前用 POST 的原件中，冻结版 500 来自 HTTP 解码 worker 的实际 EAGAIN，另保留并明确排除在 storage 路径结论外。实际失败栈（`logs/final-spawn-symbols.log`） · 先前 POST 栈（`logs/frozen-post-spawn-symbols.log`）

| 版本 | 原生冷读与独立进展 | 全部请求完成后，同 PID 仍活着 | 无请求体故障及恢复 |
|---|---|---|---|
| PY `39694111` | 唯一主循环 TID 〔本地编号〕，首读门内后继冷读和健康探针均未完成。逐次释放后六个冷请求全成功。 | 观察到的唯一 TID 为主线程，仍在。整个进程 9 条，未新增每冷读独占工位。 | status 404，未触发线程创建。恢复软值后独立 SID 的 resume 和正文回读 200。原件（`logs/py-storage-api.log`） |
| R0 `a97bd697` | 四个 `tokio-rt-worker` TID 〔本地编号〕/〔本地编号〕/〔本地编号〕/〔本地编号〕 在真实 open，第五和无关冷 SID 均为原 owner 503，健康 GET 200。放闸后四个输入准确完成。 | 四个 Tokio TID 在立即采样仍活着。锁定 Tokio 1.54.1 blocking pool 缺省 idle keep-alive 为 10 秒。 | status 404，现场没有 spawn errno，独立冷开与正文回读 200。冷读原件（`logs/r0-api.log`） · 定向故障（`logs/r0-storage-api.log`） |
| 冻结 `44562e4b` | 五个真实冷打开并行悬挂，第六个独立 SID 和健康请求先完成。 | 六个受观测 TID `〔本地编号〕/〔本地编号〕/〔本地编号〕/〔本地编号〕/〔本地编号〕/〔本地编号〕` 全留存，进程另有一个同名 `wing-storage`，共七个。 | 相同 status 输入在独立故障阶段重用闲 worker，404、无 spawn errno。恢复软值后独立冷开与正文回读 200。冷读原件（`logs/frozen-api.log`） · 定向故障（`logs/frozen-storage-api.log`） |
| 交付 `9d338ee8` | 五个真实冷打开并行悬挂，第六个独立 SID 和健康请求先完成。 | 六个 TID `〔本地编号〕/〔本地编号〕/〔本地编号〕/〔本地编号〕/〔本地编号〕/〔本地编号〕` 全从 `/proc/〔进程〕/task` 消失，进程无 `wing-storage`，仍健康。 | 同一次网关的下一条 status 实际进入 `Blocking::start`，pthread 创建 errno 11，HTTP 503 并保留 `storage I/O … (os error 11)`。恢复软值后独立冷开和正文回读 200。原件（`logs/final-api.log`） · 内核记录（`runs/final-public/spawn.log`） |

四端用相同的 8 份 JSONL 输入和 SHA-256，已成功冷开的正文逐项对账，所有种子字节保持。R0/冻结的无请求体故障阶段独立运行，先以正常 status 触发解析，再置进程软限；原冷读阶段在变更的 status 探针完成前已一次成功。PY 夹具第一次有 `AppRunner` 上下文错误，三端均未开始网关场景，第二次 PY 启动缺实际绑定端口信号，未发公共请求。两份原件均保留，修正设施后执行上述实测。四端 TID、线程总量与输入对账（`public-summary.json`） · 首次夹具错误（`logs/py-fixture-first.log`） · PY 就绪装夹（`logs/py-ready-first.log`）

```text
S=T/C/join/global-s1
run="$S/facility/run"
# Initial builds use the exact frozen tree and the exported R0 source respectively.
"$S/facility/build-one" frozen
"$S/facility/build-one" r0
"$run" cc -Wall -Wextra -Werror -O2 -shared -fPIC "$S/facility/native.c" -ldl -pthread -o "$S/artifacts/native.so"
"$run" env PYTHONPATH="$S/sources/py/libs/core" .venv/bin/python -B "$S/facility/matrix.py" py py-storage
"$run" env PYTHONPATH="$S/sources/py/libs/core" .venv/bin/python -B "$S/facility/matrix.py" r0 r0-storage fault-only
"$run" env PYTHONPATH="$S/sources/py/libs/core" .venv/bin/python -B "$S/facility/matrix.py" frozen frozen-storage fault-only
# On the clean committed result. Run labels in one evidence directory are single use.
"$S/facility/verify"
```

R0/冻结冷读主对照用历史设施提交 `c56fecb` 的 `matrix.py`，对应 `r0-public`、`frozen-public`。其冷读请求和断言与本次同源，进件后 POST 失败和无请求体 status 的量测单列。最终构建和测试路径取 Cargo JSON 真实 executable，产物摘要与相应日志绑定。验收入口（`facility/verify`） · 冻结 ELF（`logs/frozen-elf.sha256`） · R0 ELF（`logs/r0-elf.sha256`） · 交付 ELF（`logs/final-elf.sha256`） · 库测试 ELF（`logs/test-elf.sha256`）

## 交付提交门禁

- 原盘 `storage::` **146/146**，含实际 EAGAIN 前后退场、旧 fork 已接收清理、取消与关停、归档及 cutback。原 30 秒归档用例内 300 对 archive/restore 用 **18.841 秒**，并发的 600 对 resolve/open_reader 用 **18.710 秒**。保留原规模、期限与内容断言。原盘存储（`runs/storage-nvme/stdout.log`） · 聚合计时（`runs/storage-nvme/summary.json`）
- 原 Owner 五个冷开和满默认 Tokio 512 工位的真 Ask/History 定向回归均通过。存储原 70 路真实文件后续写与 1 工位隔离在原盘 `storage::` 中通过。旧 fork 测试用一个已确认执行的原生 job 取代「占满空闲池」装夹，继续断言真实普通 EAGAIN、已接收 cleanup 后继入场、完成、同名复用及关闭。冷开（`runs/owner-cold/stdout.log`） · 满 512 工位（`runs/tokio-512/stdout.log`） · 旧 fork 与新交错（`runs/storage-nvme/stdout.log`）
- `cargo build --locked --bin wing-gateway`、库测试编译、`cargo fmt --all -- --check`、注释预算（1,394 文件、0 违规）、`git diff HEAD^ HEAD --check`、严格 `cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` 均退出 0。Cargo fork 仍提示四条既有 manifest 依赖告警。构建（`logs/final-build.log`） · 严格 Clippy（`logs/clippy.log`） · 注释（`logs/comments.log`） · 状态（`logs/verify-driver.log`）

测试进程全部退出，产品和设施工作树均干净。归档墙时随实际磁盘负载，短驻 OS 线程的创建开销随真实任务量变化。宿主 OS 拒绝、R0 与 PY 不同执行器的公共语义仍按各自观察说明。全包及额外重负载由后续合流验收。静息（`logs/process-cleanup.log`） · 时间戳（`logs/timestamps.log`） · 产品树（`product-status.log`） · 设施树（`facility-status.log`）
