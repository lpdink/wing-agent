> 来源 `T/D/global/provider/handoff.md`，原件第 1–24 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# 全局架 B2 配置返修交接

提交 `8019ac1affc8c8d1ad079a0e8b85b6707dfaf9f0`，直接父 `44562e4b166291e3ea8d2415332e04e8a989cde8`，设施 `43a0e58b91c0b84cd806074aea9eece5bca2eb76`。产品改动限非 Fleet 配置。两仓干净。 [原编号逐项裁决](global-disposition.md) · [版本、首败和门禁台账](ledger.md)

真实设置读、`SKILL.md` 读和手动重载已经与 Tokio 默认池分离。锁定 PY 在实际 CPython 默认 20 个工位及额外待入任务时执行同步配置 I/O。R0 和 `44562e4` 在实际 Tokio 512 个工位及额外待入任务时要等放闸。返修用现有 `platform::blocking::spawn` 按需运行，保存 `.bak` 和主文件替换均可在 512+1 闸内完成。互斥提交和发布顺位仍由原配置事务所有。已开始的读取持跟踪令牌到物理作业结束，已取得事务的保存由原独立任务等到物理结算。真实 write EACCES 在 HTTP 为 500，原指纹冲突为 409，校验失败不写盘。 冻结保存（`logs/bound-frozen-config-save/wire.jsonl`） · 返修保存（`logs/bound-fixed-config-save/wire.jsonl`） · 锁定 PY（`logs/bound-python-config-save/wire.jsonl`）

省略 `fleet` 后实际使用默认开启配置。备份和主文档替换仍能在池满时结束。随后 PY `asyncio.to_thread` 和 Rust Fleet 默认派发的 discovery 等各自池放闸，再进入实际 discovery 并返回回执。显式关闭 Fleet 的受控输入中，返修的两次设置发送都在默认工位饱和时到达两个物理 WS，与两份 HTTP 回执逐项对账。B 同步编码在这些输入没有先于磁盘或回执形成等待；其替补 core 仍经 Tokio 默认池派发，长同步编码的影响由 B 持有。 默认 Fleet PY（`logs/bound-python-config-fleet-save/wire.jsonl`） · 默认 Fleet 修后（`logs/bound-fixed-config-fleet-save/wire.jsonl`）

备份替换门内断开真实保存连接并请求关停，进程放闸后才回收，准确备份和新主配置均在。同目录重启读回两代保存后的指纹，两个 SID 及同 SID 后继请求均使用新提示并完成。原第二轮保存和双连接场景继续通过。新增单测在一个唯一默认 Tokio blocking 工位饱和及额外闭包排队时，核对设置读取、真实写入和完整激活结果。 断连（`logs/bound-fixed-config-close/wire.jsonl`） · 重启（`logs/bound-fixed-config-restart/wire.jsonl`） · 原场景（`logs/previous-settings-fixed-sha/summary.json`）

Locked build、相关配置 107 项、严格 Clippy、fmt、diff、注释预算和自检通过。Cargo 有冻结版已有的四条 manifest 依赖提示。整体覆盖与合并后全包由组合门禁承担。风险为按需创建的真实 OS 工位资源，底层 `io::Error` 记入配置错误。保留设置公开回执和物理文件失败的现有边界。 复现命令（`facility/README-config-global.md`） · 原盘门禁（`logs/delivery-tests.log`） · 严格 Clippy（`logs/delivery-clippy.log`）

```text
M=T/D/global/provider
export CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="$M/facility/run-test-isolated"
cargo build --locked --bin wing-gateway
cargo test --locked -p wing-gateway --lib config:: -- --test-threads=2
cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
cargo fmt --all --check
git diff --check 44562e4b166291e3ea8d2415332e04e8a989cde8..HEAD
python3 -B scripts/ci/comment_budget.py
python3 -B scripts/ci/comment_budget.py --selftest
```
