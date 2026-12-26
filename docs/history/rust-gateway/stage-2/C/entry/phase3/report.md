> 来源 `T/C/entry/phase3/report.md`，原件第 1–47 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# C-entry phase3 · 1024/1025 steer 集成退修

交付 `d614cd81f22a50078d127a76540f1d6036296096`，父提交 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`，由干净 `242f1dc3` 快进。原 〔执行身份〕 SID `〔会话标识〕`，模型 `codex/〔执行身份〕`。交付仅修改 `session/owner/{live.rs,mod.rs,tests/composed/wire.rs}`，树干净。原 steer 用例字节与基线相同，SHA-256 `fcda163161b0ec88575b5340226736d39fdfc8f02ca71c989e03a6973a3e1852`。保持 90 秒总期限、两批先后、每项 HTTP/WS ACK、完整原文、持久化顺序和计数、真实 Provider、近期 RID 和下一轮断言。仍有原盘时限风险，最终无探针 LLVM 未通过。交付 SHA（`delivery-sha`） · 原夹具摘要（`steer-fixture.sha256`）

## 独立原盘与插桩证据

各入口共用本步骤 `run`，PID 与网络 namespace 隔离，私有回环端口、HOME/WING_HOME/Cargo 和会话根，清除编排变量。高水位 `TMPDIR` 设置为各 run 的 Btrfs/NVMe 实盘目录，原测试用自己的子目录。基线与最终无探针运行采用同一 wrapper。包采样另在私有网络中给采集器 `CAP_NET_RAW`，在启动测试 ELF 前降去全部能力。Cargo 锁定 jobs 2，dev/test debug 0，incremental 0。运行顺序串行。墙时与 CPU 是外层 libtest 加子进程的 `wait4` 聚合，由 `getrusage(RUSAGE_CHILDREN)` 复算，CPU 列为 user+system。表中原件保留所有失败及未达到的阶段，测试支线与真实外部验收分别记账。

| ELF / 运行 | 墙时秒 | CPU 秒 | 实际结果 |
|---|---:|---:|---|
| e259ae67 原盘，无采样 | 20.145 | 1.452 | 真实 16 字节 Ping 到达，旧读者误报 `unexpected WebSocket message Ping`，退出 101。原对照（`runs/baseline-disk/stdout.log`） |
| e259ae67 LLVM 原盘，无采样 | 20.115 | 1.689 | 同一首个控制帧原因，退出 101。原对照（`runs/baseline-disk-llvm/stdout.log`） |
| e259ae67 加诊断读者和打点，原盘 | 57.801 | 5.623 | 1024/1025 均完整。首批 ACK 检查点 28.660 秒，次批 28.103 秒，各自从开批计。2 个 Ping 都回复了准确 Pong。原件（`runs/diagnostic-disk-normal/stdout.log`） |
| 同诊断 ELF，仅升级后 WS fd 设 `TCP_NODELAY` | 76.734 | 5.884 | 1024/1025 均完整，3 个 Ping/Pong 相符。≥30 毫秒相邻小帧间隔 2→0，同时 metadata 磁盘样本变慢。该对照仅说明 TCP 尾部间隔。原件（`runs/diagnostic-disk-nodelay/syscalls.log`） |
| d614cd81 原盘，采样 | 90.016 | 5.432 | 4 个真实 Ping/Pong 精确匹配。第 1 批完整，第二批等第 972 条 HTTP 请求的确认，已见 971 对 `delivered/queued`，未释放第二个 Ask。原件（`runs/candidate-disk/stdout.log`） |
| d614cd81 LLVM 原盘，采样 | 90.018 | 5.030 | 4 个真实 Ping/Pong 精确匹配。第 1 批完整，第二批第 920 条已请求，已见 919 对帧，未释放第二个 Ask。原件（`runs/candidate-disk-llvm/stdout.log`） |
| d614cd81 最终原盘，无采样 | **81.276** | 4.641 | **通过**，两个批次均已完成所有断言、真实 Provider 与后继终帧。原件（`runs/final-disk-untraced/stdout.log`） |
| d614cd81 最终 LLVM 原盘，无采样 | **90.020** | 4.628 | **失败**。第 1 批完整，第二批在 ACK 检查点前到 90 秒期限。这次没有载入探针或抓包。原件（`runs/final-disk-llvm-untraced/stdout.log`） |
| e259ae67 隔离存储并行诊断，原盘 | 70.063 | 5.172 | 两档完整。实际 file fsync 重叠 6.215/8.582 秒，未减少 fsync 次数。此项只作为存储接线证据。原件（`runs/storage-parallel-disk/stdout.log`） |

原样 e259ae67 在 tmpfs 控制运行原盘构建 1.86 秒、插桩 2.20 秒通过，时间早于首个真实心跳。它只用于区分文件持久化等待。表中最终候选原盘采样与无采样结果各自保留，插桩在两者都到期限，可排除观察开销是失败的必要条件。复算与 ELF 摘要（`final-audit.json`） · 无采样插桩 profile（`profiles/final-untraced.profdata`） · 阶段差异（`stage-timing-diagnostic.patch`）

## 首阻与最小交接

1. **首个可见故障为合法 Ping。** 公共测试工具 `tests/composed/wire.rs::frame` 原只允许 `Text`，碰到实际心跳即 panic。现在按 Tungstenite 排队自动回复的约定 `flush()`，合法 Pong 继续读。一个原有 8 秒 `timeout` 包住所等业务帧和全部控制帧，保持 WS 错误、断开、Close、Binary、非法 JSON 及错误业务帧失败。新增真实握手后的 Tungstenite 双端 frame 测试，确保服务器先看到同载荷 Pong 才发业务帧，另验保留错误分支。高水位真实网关抓包独立验证实际心跳。
2. **读者修正后，总期限首先耗在每条 HTTP 入队确认前的同 SID 持久化。** `session/http/routes.rs::send` 等待 `SessionPort::post`，`owner/mod.rs:1156` 请求在 writer Gate 内等 `Live::save`，确认当条记录的互动时间 metadata 后才发布两个事件并返回 HTTP ACK。基线读者诊断完整样本，2,049 个循环的 HTTP ACK 合计约 **56.085 秒**，同一请求链上 `Live::save` 样本合计约 **54.010 秒**，Gate/加载约 34 毫秒、准备约 114 毫秒、发布区间约 116 毫秒、恢复约 3 毫秒。两批共 4,103 次 WS 编码和 4,103 次测试端解码，约 95 毫秒及 52 毫秒，每个事实对应一次编码和一次读端解析。`pending_view` 保留已观察事件用的一份字段副本，metadata 恢复拷贝、门内准备及发布的证据上界均已包含在阶段时序。读完 HTTP 后等待 `delivered` 合计约 0.123 秒、等相邻 `queued` 约 0.184 秒。没有随既有队列长度增长的二次热路径证据。
3. **盘符号和首个缺失 ACK 可定位。** `storage/session.rs::save_metadata` → `storage/session/metadata.rs::{save,install,clear}` 的已存在会话每条 metadata 交易通常有五次同步，两次暂存文件同步和写 proof、原子替换、清理 proof 对应的三次目录同步。候选普通采样在 90 秒内的这两会话同步调用合计约 **86.05 秒**，插桩合计约 **86.48 秒**，均主要是单条交易串行等待，测试总 CPU 约 5 秒。包里后一条 HTTP 已入站，后续没有其 200 或相应的 `delivered`/`queued`。普通末处只看到它首个临时文件 fsync 返回，LLVM 看到两个暂存和首个目录 fsync 返回。业务 history 同步次数及时间远少于入队 metadata，前一批合并历史和后继已真实确认。候选普通 trace（`runs/candidate-disk/syscalls.log`） · 候选 LLVM trace（`runs/candidate-disk-llvm/syscalls.log`）
4. **相邻帧 TCP 拖尾为次因。** 全部 WS 升级服务端 fd 初始 `TCP_NODELAY=0`。真实 TCP_INFO 记录许多第二帧发送时短暂留在 `notsent_bytes`，包上确有约 40 毫秒尾部。隔离对照在同一 ELF 上只给升级 fd 启 `TCP_NODELAY`，≥30 毫秒相邻间隔消失，HTTP metadata 阶段墙时仍主导。B 可独立对 `platform/http.rs::serve_with_shutdown` 已接受 socket 的选项做传输验收。当前跨域首阻交 `storage/session/metadata.rs::{save,install}` 与 `storage/disk.rs::stage_atomic`。
5. **存储诊断是可隔离的最小交接。** 外部副本仅把两份暂存文件的 `sync_all` 并行，等待两者完成后发布 proof，三个目录屏障、文件替换和验证原顺序保留。仍真实跑足两个批次，无配置或 deadline 调整，并在 70.063 秒通过。相对现有串行策略的实际 fsync 并行重叠可证，总墙时还和当时盘延迟有关，57.801/70.063 两个样本不能当作同负载吞吐比较。合流前需由 storage 归属验证 OS 创建/同步故障、旧/新证明恢复、归档与 cutback，再按相同原盘和 LLVM 用例验收。Python `session/session.py:1455–1501` 要求每次输入保存 `last_interaction`，`store/file.py:688–702` 和 `common/fs.py:60–100` 用文件 fsync + replace。Rust 的附加持久确认还承担旧/新证明与恢复，entry 不能通过聚合、延后或省写 metadata 改掉这条语义。外部隔离差异（`storage-parallel-diagnostic.patch`） · 同步重叠原件（`runs/storage-parallel-disk/syscalls.log`）

交付 owner 保留单 SID Gate、同步发布切面和每次写确认。已有 `Hub::publish_group` 对两条已接受输入事件统一一次匹配和入队，保证 `delivered` 紧随的是对应 `queued`，各订阅过滤仍分别判断，从原先两次发布和一次重复收件人检查收敛到单次组发布。WS 仍发送两个原有事件。B 若继续将 owner 流接统一连接投递，保留该切点、各自过滤、计费及顺序。该清理只减少有证据的 matcher/锁开销，总门槛仍受盘主因约束。

## 复验与门禁

```text
P=T/C/entry/phase3
CARGO=〔本地路径〕
"$P/run" "$CARGO" test --locked -p wing-gateway --lib session::owner:: -- --test-threads=2
"$P/run" "$CARGO" build --locked --bin wing-gateway
"$P/run" "$CARGO" fmt --all -- --check
"$P/run" "$CARGO" clippy --locked -p wing-gateway --all-targets -- -D warnings
"$P/run" "$CARGO" clippy --locked -p wing-gateway --all-targets -- -D warnings -A dead_code
# 取指定构建日志中的 lib harness 路径，分别为普通和 -C instrument-coverage。
"$P/run" python3 "$P/run-harness.py" fresh-run-name "$ELF" session::owner::tests::real::steer_batch::integrated_steer_uses_durable_receipts_past_recent_window
```

相关 owner **161/161** 通过，覆盖入队、定向 ACK、取消、失败、重放、归档、Wake 和 S1 原门控。锁定 build、fmt、diff、注释检查通过。严格 Clippy 仍报 B `session/http/budget.rs` 的九项生产 `dead_code`（测试编译三项），命令行只放行该 lint 后全目标通过，源码和配置中的 lint 保持原样。原盘和 LLVM 原件可由各 `summary.json` 取精确命令与 ELF 哈希。最终插桩仍失败，整包原盘与生产行覆盖最终门槛留给原独立 verifier。相关回归（`logs/owner-regression.log`） · 锁定构建（`logs/final-build.log`） · 严格 Clippy（`logs/final-clippy.log`） · 补充 Clippy（`logs/final-clippy-dead-code-excluded.log`） · 最终差异（`logs/delivery-diff.log`）
