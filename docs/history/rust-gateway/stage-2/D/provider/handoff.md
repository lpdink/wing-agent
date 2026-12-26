> 来源 `T/D/provider/handoff.md`，原件第 1–60 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/provider 交接

产品改动仅 `crates/wing-gateway/src/provider/`。合并者以本材料目录 `ledger.md` 的最终提交为准。`decisions.md` 对应总决策表字段，`logs/` 留存运行结果，`verification/` 是独立 Git 验证库。

## 跨域接线

- C `agent/stream.rs` 仍可在 Provider 已完整交付后用 `MAX_STREAM_BYTES` 16 MiB／`MAX_STREAM_FRAMES` 262144 中止 ReAct，`measure_blocks` 是另一处。Provider 端口测试覆盖这些旧值，合并整体验收应在 C 处理后复跑公开 WS 形态。C `storage/executor.rs` 的 storage 工位与 agent 历史 live window 容量实际拦住高并发 public create。`logs/{r0,r1}-pool-default.log`、`logs/{r0,r1}-admission.log` 为失败证据，`logs/py-pool-default.log` 为 Python 的 2000/2001 对照。
- C 的 `generate_validated` 每次生成重新获取 lease，lease 同时固定配置投影、压缩窗口及 transport，reload 与在途重试有测试。Python `react_loop.py::_call_llm_validated` 在无 await 区间做晚解析再进入 generate。现有 Rust lease 跨 await 可钉住切换前代际，而且一直持有该 client，若合并者需要把没有启动请求的 lease 改成 Python 式晚解析，请在 C 与 provider prepare/generate 协议协作，保留模型配置与执行 transport 的一致性。显式 shutdown 会取消并 join 已登记工作和撤销 ticket。外部持有的旧 lease 的 idle client 随最终引用销毁。
- B 与 config 专职 〔执行身份〕 `boundary/provider.rs::RetryPolicy` 超时/重试表示上限由边界拥有，`config` 的有效 JSON 超 `u64` 整数表示决定显式 `max_connections=2**64` 能否到 Transport。Provider 内覆盖可表示的全部正 `u64`。Python 依赖已实测接受 `2**64`。合并后的配置校验、协议类型与 retry API 需要同一项处理。
- Cargo 专职 〔执行身份〕 当前 `serde_json` 默认深度 128、工具整数 Value 超出精确表示、HTTP/1 parser 头数与 HTTP/1 独立 write timeout 有剩余差异。见 D-provider-13。若调整 serde feature，应核对 `Document`、Rust TUI/协议镜像、历史落盘和栈深，并在真实工具参数输入上回归。仅调整计数阈值无效。
- Provider 的媒体字长/引用输入验证保留；底层媒体文件能力和上传大小归 storage/session 与产品配置。具体媒体 read 缺失或错误仍降级成占位，单请求缓存未跨会话扩张。

## 复验命令

```text
T=T/D/provider
export CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
cargo build --locked --bin wing-gateway
cargo test --locked -p wing-gateway --lib provider::
cargo fmt --all --check
cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
git diff --check
python3 scripts/ci/comment_budget.py
"$T/verification/run-blackbox" r1 bytes --binary "$PWD/target/debug/wing-gateway"
"$T/verification/run-blackbox" r1 lifecycle --binary "$PWD/target/debug/wing-gateway"
"$T/verification/run-blackbox" r1 pool --limit null --active 100 --binary "$PWD/target/debug/wing-gateway"
"$T/verification/run-blackbox" r1 pool --limit default --active 2000 --binary "$PWD/target/debug/wing-gateway"
"$T/verification/run-blackbox" r1 admission --active 4096 --binary "$PWD/target/debug/wing-gateway"
"$T/verification/run-coverage"
```

Python 基线依赖由 `git archive 3969411147d84ad89946a90a1cc1a3e16a94dc95` 解包，随后 `uv sync --frozen --offline --package wing-gateway --package wing-probe --no-install-workspace`。相同黑盒脚本的 `py` 使用此解释器，`r0` 使用同目录 `r0-wing-gateway`。黑盒 runner 建独立 PID/net namespace 和全新测试 home，临时网关收到 SIGTERM 后退出。

## 审后收口

唯一 Reviewer `〔会话标识〕` 已整支静息。见 `review.md` 与 `review-disposition.md`。产品最终 SHA `a5d8ea6a54e0cc773b5c3c4aaee5c34e07b02ada`。验证设施 SHA `1bc08b0b24079f65c679d31e54f9e61b91db9074`。

合并时逐项接入并复验的审查阻塞为 B1 公共 config 准入、B2 i64 配置入口、B3 HTTP/1 header/阶段 I/O、B5 C 流和历史/存储、B6 serde JSON 深度和数值。已处置 B4 Anthropic 真实 HTTP EOF 和 B7 128 MiB 断言。优先复现 `anthropic-eof`、`response-headers`、默认 2000 与 admission 4096 公开场景。Python idle 的 5s 过期在下一次分配时清除，Rust Hyper 可主动清理，当前分别按依赖实际机制运行，若需精确对齐此点与 B3 同路处理。

```text
"$T/verification/run-blackbox" r1 anthropic-eof --binary "$PWD/target/debug/wing-gateway"
"$T/verification/run-blackbox" r1 response-headers --binary "$PWD/target/debug/wing-gateway"
"$T/verification/run-r0-admission"
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="$T/verification/run-isolated" \
  cargo test --locked -p wing-gateway --lib provider::
```

最终验证库 `d80da6783055f3cceb0af0e3e6a6d17b985189ee`。标准检查全绿，74/74 本域测试。覆盖率以 `logs/delivery-coverage.log` 为准，仅计 provider 生产文件，94.04% 行、90.95% 函数、91.14% 区域。覆盖率运行还通过四条真实装配测试。Clippy 退出 0，Cargo manifest 报既有未用 `image`、`tracing-appender`、`walkdir` 依赖。

实证入口为 `logs/r0-provider-admission.log`、`logs/delivery-test.log`、`logs/delivery-{bytes,lifecycle,anthropic-eof,pool-null,pool-one}.log`。HTTP 响应头条数复现使用 `logs/delivery-response-headers.log` 与 `logs/py-response-headers.log`，值域对照使用 `logs/{r0,py,r1}-wide-connection-limit.log`。后两组脚本退出 0 表示已稳定复现差异，仍属待接线项。

## 整组双审返修交接

本轮 product `82ad0a9657fde80ded139126bf050be115507722`，直接父提交 `b601787adb3258bf5029fb66f7e43a089d69e12d`，设施 `c636c6e363d06d77840a2c8c15b2785355f6f262`。逐项处置与最小依赖方案见 `group-fixes.md`，决策 D-provider-15 至 18。

- config 联合验收接通 `image_max_bytes` 正 `u64` 的 YAML、settings、reload 与媒体出站。Provider 已保存无损 cap 并按 signed 媒体引用真实比较，负配置与异常引用走原诊断。
- Cargo/HTTP 接线仍阻塞 101 个额外正常短头、独立读写阶段、物理池按全池数裁剪及惰性到期。`logs/group/` 已对照真实 socket ID、真实阶段错误和完整响应。接线需要 TLS/代理协商后的原始连接接口及 h11 语义，保留现有认证、代理、关闭与回执，再跑默认 2000、null=100、1、23、429/401、Anthropic EOF 和取消。
- Cargo/B/C 接通精确业务数字和栈安全文档。Provider 已修未消费 envelope 深树影响正文和用量。C compaction 旧测试将屏障移至真正取得 Retry 后、ACK 前，留下原真上游截断、草稿与取消断言。公共全包门禁及组内联合验收应使用实合候选。

本轮门禁见 `logs/group/{delivery-build,delivery-test,clippy,fmt,diff,comments,coverage}.log`，全部退出 0。Provider 77 项通过，生产行覆盖率 94.30%。独立复现的 C compaction 失败和 HTTP/1 差异仍按前述接线收口。
