> 来源 `T/B/http/group-fixes.md`，原件第 1–27 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-http 整组双审返修

起点 `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`。唯一 Python 行为基准 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。本轮修改 `platform/{logging,instance,startup,mod}.rs` 和 `main.rs`。两份审查分别位于 `B/architecture/review.md` 与 `B/correctness/review.md`。

| 审查编号 | 处置 | 同输入证据 |
|---|---|---|
| 架构 S3 | 日志记录 listener 启动失败沿现有 startup 服务错误退出。删除把普通 tracing record 切到直报通道的降级。正常记录继续用同一 FIFO、4096 条、末 64 条警告保留、半满恢复通知及七日轮转。真实线程启动错误作为 cause 保留。 | 注入记录线程 `pthread_create` 返回 EAGAIN 时，基线在单路和双路故障下都继续服务 HTTP 200。返修版两者退出 1、释放绑定端口，并显示实际错误。正常配置真实 HTTP 健康和 SIGTERM 通过。只注入直报线程失败时，HTTP 200，日文件继续写入，含一次 stderr 线程启动错误。Python `common/logger.py:395–412,502–523` 调用 `listener.start()`，同入口注入异常后未进入服务。 |
| 正确 S5 | 最终进程入口在 `start` 返回、Tokio runtime 已退出后，从可用的 stderr 直接显示缓存的直报线程启动错误及原 `StartupError`。服务错误另显示原 cause 文案。正常 console 依旧由原异步诊断路径写出。进程退出码仍来自原错误。 | 用本地已监听 socket 制造真实 `EADDRINUSE`，同时只对直报原生线程注入 EAGAIN。基线退出 1 且 stderr 空。返修版退出 1，同屏记录 EAGAIN 与 `Address already in use (os error 98)`。未创建日记录目录。双线程故障另在 stderr 同时报告两个启动错误。 |
| 架构 S4、正确 S6 的 B 平台 NSS | 平台 `resolve_paths` 的 `getpwnam_r` 只在 ERANGE 时增长 scratch，检查整数表示和实际 `try_reserve_exact` 错误，其他 errno 原样返回。维持 `--check-cutback` 路径、既有账号缺失错误和异步装配的阻塞卸载。 | 用合成 NSS 使记录要求 1,048,577 字节而 home 很短，基线到 1,048,576 得 ERANGE。返修版到 2,097,152 成功解析，再到该 fixture 持锁目录并退出 75。注入 EIO 得原 errno 5，空结果保持 NotFound。Python 3.12.13 的 `pwd.getpwnam` 和真实 `config/loader.py::get_wing_home` 在同合成记录均成功。 |
| 架构 S4、正确 S6 的 holder | 去掉展示 `host` 和 `version` 的 200 字符截断。保留控制字符替换、原 flock、原目录和文件身份判断、读取 64 KiB 及退出 75。 | 真实持锁 fixture 使 JSON 分别恰好 65,536/65,537 字节。前者展示超过 200 字符的 host/version 尾部，ESC 仍变成 `?`。后者 JSON 跨出读取边界，按未知 holder 显示。基线前者可读但尾部丢失。PY `gateway/instance_lock.py:58–59,88–123,226–233` 相同读取与完整值边界。Rust 常驻用例增加非 ASCII 长值和两个相邻字节边界。 |

## 命令与原始记录

`D=T/B/http`。所有测试用 `D/group/isolation/run`，每次启用独立 PID、用户、网络 namespace 和 loopback，清除额外 capabilities，显式设置 HOME、WING_HOME、会话和临时目录，构建 jobs 2。故障输入、数据、监听和抢锁进程均为本轮生成。`LD_PRELOAD` 只给隔离测试子进程，计算目标线程地址使用实际二进制的 `nm -S`，与当前全局环境无关。

- `cargo build --offline --locked --bin wing-gateway` 分别在审查起点与返修源码运行，各自只在 D 固化产物。用 `cc -Werror -Wall -Wextra -shared -fPIC -o "$D/group/fault.so" "$D/group/fault.c" -ldl` 编译故障夹具。`"$D/group/isolation/run" python -B "$D/group/probe.py" "$D/group/wing-gateway-base" "$D/group/fault.so" base` 与 `wing-gateway-fixed`、`fixed` 比较。BSD/Windows 的本轮原生故障复验待各平台运行。日志 `group/logs/{base-build,base-probe,fixed-probe}.log`。
- `"$D/group/isolation/run" env LD_PRELOAD="$D/group/fault.so" TEST_NSS_HOME="$D/group/isolation/home" 〔本地路径〕 -B "$D/group/py-probe.py"`。从同一 PY 工作副本运行真实 `pwd`、logger、holder 和 loader，已用 `cmp` 校验关键源与 PY Git 对象逐字节相同。注入的 Python listener 启动失败导致实际异常传播，解释器退出时还记录了 half-initialized handler 的副异常。日志 `group/logs/py-probe.log`。
- `cargo fmt --all --check`、`cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings`、`python scripts/ci/comment_budget.py`、`git diff --check`。`cargo test --offline --locked -p wing-gateway --no-run` 后把本轮产物固化到 D，隔离运行库 `platform:: --test-threads=4 --nocapture` 与入口 `--test-threads=4`，以同一 synthetic NSS 替代既有账号查询。最终状态与 SHA 见下方。

## 风险及交接

- D `config/input.rs:160–182` 原生 `~user` 入口仍有一次性 64 KiB，正常生产配置加载从该入口走。适用同样 `getpwnam_r` 合成夹具。64 KiB holder 读取是不同对象，有明确 PY 证据。其他 D 的 config/provider/audit/工具资源策略和错误形状归各原生 owner。
- 两份报告提及的 Hyper/http、WS 依赖、WS 握手、客户端和共享执行器混载归对应步骤。此轮没有改网络协议或依赖。同步 stderr 只发生于启动失败的进程收口，无法写入操作系统 stderr 时仍保留原失败退出码。

## 交付

返修 SHA `d4407e10f962e322789b5c460a33678ded253a46`，直接父提交 `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`，工作树干净。平台定向测试 104 项、二进制入口 4 项通过。锁定构建、fmt、Clippy、注释预算和差异检查均通过。Clippy 保留既有 manifest 未使用依赖诊断。原始结果见 `group/logs/{verify,test-build,platform-tests,main-tests,fmt,clippy}.log`。整组最终整包与覆盖由接线执行者验收。
