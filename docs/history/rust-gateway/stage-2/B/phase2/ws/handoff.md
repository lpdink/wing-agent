> 来源 `T/B/phase2/ws/handoff.md`，原件第 1–27 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B-ws 第二轮交接

起点 `9e39af82ff9666dd13209277ace1d085657c6ef0`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。负责正确 S4、架构 S6、B-WS-G06、B-join-G05 的 WS 入站。逐项证据见 `decisions.md`。独立验证设施冻于本目录 `facility/`，SHA 见 `facility.sha`，未进入产品提交。无派发、无复审。

## 实现与验证

- 锁定 Python `uv.lock` 的 Uvicorn 0.55.0、websockets 17.4、httptools 0.9.0 取真实 Git 对象。执行链为 `uvicorn.Config(ws="auto")` → websockets Sans-I/O。PMD 默认启用，Uvicorn 配置两边 12 位窗口。无 client window 报价时 Python 接收 15，合法报价中的 no-context takeover 回显，server window 8 报价可跳到后一个，重复参数对应扩展报价拒绝。最终同输入对照通过。
- 在现有 Tungstenite 前加入窄入站适配。先读长度并对照当前消息剩余量，再读取 mask 和正文。未压缩帧原样传递。协商压缩帧做一次掩码去除和一次增量解压，将已解压的帧交现有实现做 UTF-8、消息拼装和控制处理。原始客户端帧仍必须有 mask。读取不能隐式增加每连接外的限制。解压后的 16 MiB 及 +1、没有 mask/正文的未压缩、压缩续帧超限均用真实 TCP 验证。保留鉴权、角色、按实例登记、真实 I/O 错误、写队列、事件顺序和已有心跳/关停行为。
- 最小依赖为 `wing-gateway/Cargo.toml` 直接使用锁定图里已有的 `zlib-rs` 0.6.9（`std`，不启用默认 C allocator 特性），用于真正支持 PY 和 RFC 允许的解压窗口 8。`Cargo.lock` 仅增加 `wing-gateway` 到该既存包的边，版本、校验和、客户端依赖保持原样。无整库复制。依赖候选阅读点和源码保存在外部 `dependency-study/`。Ratchet 固定 frame 上限后再累计，soketto 的超量分支先等 discard 正文，sockudo-ws 的 compressed 路径在整个消息凑齐后才解压，换现有库不能独自满足两项时点条件。
- 采用单次有限的基础 codec 步骤处理能立刻完成的小压缩帧，继续工作复用平台现有可撤销 worker，不额外创建独立全局池，也不把大解压搬到 Tokio worker。真实关停会释放尚未接领的解压作业，已开始的正常完成与跟踪。真实 TCP RST 后站点连接实例能够重新注册。大压缩分片仍可能另起一个平台已存在的原生 worker 作业，原接线人负责生产多会话高流量的线程与吞吐复测。
- 使用 A 原始 `[ws-257, ws-named-129]` 结果所在 `A/control/{r0,py}-control-final/summary.json`。R0 分别在第 257 握手回 503 和第 129 具名欢迎前回 1011。冻结 D+B 和最终 D+B 都在 129 个具名工具连接及 257 个匿名连接仍同时打开时，核查独立 health、真实 owner create/get 和现有连接 Ping，拒绝重复 ID、坏认证和未声明工具身份，并完成同名释放后重连。D 的旧 attach 拒绝在本轮起点已移除，WS 步骤不改 D。PY 同输入同时通过。

## 原始命令与结果

- `facility/isolated.sh cargo build --offline --locked --bin wing-gateway`，`base-build.log`、`build-final.log`。基础与最终真实工件独立复制到 `bin/`，`binary-sha256.txt` 储存其 hash，`artifacts-*.jsonl` 指向构建产物。
- `facility/isolated.sh <锁定 CPython 3.12.13> -IB facility/probe.py {baseline,python,final}`。Rust 两档加 `--binary <冻结二进制>`，基线另加 `--baseline`。详见 `facility/README.md`。`baseline-real.log`、`python-real.log`、`final-real.log` 保存原始实证；真实服务器日志为 `*-gateway.log`。最终与 PY 在续帧声明超限、压缩报价、+1、上下文和异常场景一致；基线保留无协商、等待超限续帧正文的实证。
- `facility/isolated.sh cargo test --offline --locked -p wing-gateway platform::ws -- --test-threads=1 --nocapture`，`ws-final.log` 59 项通过；同一工件运行 `session::http::tests::resources` 18 项和 `session::owner::tests::composed::wire` 5 项通过。`mask-final.log` 有在已协商连接上实际发送未掩码帧 1002 的补验。保留既有 8 MiB 软分片、16 MiB 出站兜底、逐连接 128 MiB 恰好接收和 +1 回收、待发及已出队未发计费、慢端保活、错误、持久连接、关停、控制和取消断言。`ws-first.log` 记录早轮旧测试假设客户端能在已关闭 socket 上成功写完 8 MiB 超限正文；最终保留恰好大小测试并用无尾部的续帧声明检验原超限断言。整组整包和覆盖归接线执行者。
- `cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings`、`cargo fmt --all --check`、`git diff --check`、`python3 -B scripts/ci/comment_budget.py` 通过。四条既有 Cargo manifest unused-dependency 诊断保留在 `clippy-final.log`。隔离工具检查 `isolation.log` 记录测试进程所有 Linux capability 集合为零、实际仅私有 loopback，独立 HOME/WING_HOME/会话目录、临时端口和已清除的编排身份，Cargo jobs 2。

## 合流待决

- 本轮按 WS 入站范围交付。协商后本端应用出站继续使用 RFC 7692 允许的未压缩 data frame。真实选择 `permessage-deflate` 的同输入欢迎帧，PY `RSV1=True`、Rust `False`，见 `python-real.log` 与 `final-real.log`。这保留既有应用帧、单写端和预扩展计费，协商后的客户端互通已实测。若进一步要求等同出站压缩、字典复用和带宽，需要负责出站的接线单独验证。不能用压缩字节替代应用帧的 128 MiB 计费。
- 保活过期且既有 event 已部分写入时，单 writer 仍可封闭底层 socket，对端可见 EOF/reset。客户端 64 MiB 重组窗、1024 分片及既有客户端行为未改。HTTP parser 的头组、目标、chunk 元数据，以及 settings/NSS、C/D 跨域例项按原分工，未接入任何 C 中间产物。

最终提交 `688da4be979b89362d784356c57231d5eed6d05f`，父提交为 `9e39af82ff9666dd13209277ace1d085657c6ef0`，产品及验证设施工作树干净。范围清单 `delivered-paths.txt`，提交门禁 `commit.log`。

最终提交后重新 locked build，工件与冻结二进制 SHA-256 相等，再跑真实网关结果见 `committed-real.log` 与 `committed-binary-sha256.txt`。
