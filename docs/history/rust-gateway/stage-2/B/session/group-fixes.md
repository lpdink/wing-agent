> 来源 `T/B/session/group-fixes.md`，原件第 1–42 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# B-session 整组返修

起点 `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`，交付 `fa3e0e1e44979cc9b7ecf71fafcebd60828d5782`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。输入为 `B/architecture/review.md`、`B/correctness/review.md`。范围是 `session/http/`、`platform/ws/wire.rs` 及经它引入的独立测试、`boundary/mod.rs` 与新共享 `boundary/json`。受保护的 `session/http/tests/resources.rs` 和 `platform/ws/tests.rs` diff 为空。完整路径清单见 `group/logs/after-scope.log`。

## 架构 B1 · 列表实际线帧尺寸

`session/http/list.rs::build_deltas` 与 `platform/ws/wire.rs::encode` 共用 `boundary/json.rs::AsciiJson::Compact`。预检直接用该 formatter 计数，writer 用该 formatter 写字节。普通事件继续使用 `Spaced`。`Frames::new` 的实收计量与 list 预检保持一致。保留 8 MiB 阈值、按 upsert 递归拆分、成功前缀和不可拆时下一 seq reset。

锁定 Python 在实际 `GatewayServer` 的 HTTP 列表订阅和真实 Uvicorn WS 连接上实测 DEL 占 1 字节，BMP 与非 BMP 照旧转义。合成列表行只替换 watch 的单行读端，仍经过 Python `_flush`、`SessionListChanged.model_dump_json` 和单连接 writer。Rust 整组审查树在相同端点回归中将真实应为 8,388,608 字节的候选直接返回 52 字节 reset。返修后，真实 HTTP list/subscribe → owner 端口 → 真实 WS writer 收到正好 8,388,608 字节的单条增量。下一批的有效前缀以 seq 2 发出，剩下单行实际多 1 字节时以 seq 3 reset。重订后一代从 seq 1 推进。同时直接断言预检测长等于 writer 准入使用的 `Frames.bytes`。

证据 `group/logs/python.facts` 的 `list exact`，`group/logs/before-list-test.log`，`group/logs/after-session.log` 中 `session_http_list_actual_frame_bytes_include_literal_del`，`group/logs/after-ws.log` 中 `ws_wire_compact_measurement_matches_charged_frames`。

## 架构 B2、正确 B5 · HTTP 和 WS 的完整 JSON 解码

新增共用的迭代词法和结构校验，先处理完整输入，再做 `RawValue` 字段投影。HTTP 仍在原 blocking worker 收尾，WS 仍由原调用者安排解码。HTTP 字节路径按 CPython `json.detect_encoding` 和 `surrogatepass` 处理 UTF-8、UTF-8 BOM、UTF-16/32 大小端与 BOM。WS 仍接收 transport 提供的 UTF-8 text，不把 WS 二进制改成 JSON。共享 `RawObject` 仍支持最后一个重复键、既有字段类型处理和忽略未知字段，跳过不能命中协议字段的 lone surrogate key。`NaN` 和 `±Infinity` 可通过全文解码，字段投影保留原有限值类型检查。独立验证已确认输入真实 surrogate 出现在已知 `content` 时仍得原 400 信息。

- 整数只计词法整数字面量的十进制数字，负号不计，完整合法的小数和指数另行处理。未知字段和被后值覆盖的键先经过全文校验。锁定 CPython 的 `sys.get_int_max_str_digits()` 为 4,300。在实际会话端点测到 4,300 收到业务响应，4,301 返回 HTTP 400 并在 WS 走异常断开。含 4,301 位的合法小数、指数和字符串保持可读。优先序遵循原解析位置，早到的转换错误先于后置非法 token，早到的语法错误先于后面的整数或深度。额外根 token 与前导零走语法错误。HTTP 保留 422 `JSON decode error` 与 400 `There was an error parsing the body`。WS 语法错误后仍能处理该连接下一条请求，运行时转换/递归失败经已有 1006 清理精确连接实例。
- 深度以实际根容器计数，首个容器也占一层，空末端容器也占一层。锁定 CPython 3.12.13 Linux x86-64 的 `cpython/pystate.h` 为 `C_RECURSION_LIMIT 10000`，二进制 `_json` `scan_once_unicode` 对容器递归。FastAPI/Starlette 与 Uvicorn 的完整 TCP 实测才是采用值。HTTP root 9,992 成功、9,993 失败。WS root 9,993 成功、9,994 失败。放在普通请求根对象的未知字段内，分别还能嵌套 9,991 和 9,992 层。数组、对象、混合、空数组和空对象、标量末端都跑相邻值。`sys.getrecursionlimit()` 的 1,000 是 Python 栈参数，未用于判定。这是锁定运行时的继续转移，Rust 校验本身使用显式栈。
- 3c8 原生 Rust 实测 HTTP 4,301 位未知值错误进入业务，两个入口仍能忽略 16,000 层字段。WS 已有整数限制在语法错误与该限制相邻时顺序错误。UTF-8 BOM、UTF-16/32 原先走 422。最终实际 Rust 网关与锁定 PY 原生端点在 49 项结构化观察完全相同。验证包含同一 synthetic SID 的真实 provider 成功及持久化检查。超限 HTTP/WS 保持 provider 调用总数 1，真实历史只保留 1 条已确认用户消息，健康 API 继续 200。Rust WS 另用明确同 SID 连接身份复用测试，验证运行时异常只关闭原实例，健康连接继续进入 owner。

证据 `group/logs/rust-before-probe.log`，`group/logs/python-final-probe.log`，`group/logs/rust-final-probe.log`，`group/logs/python-rust-comparison.log`，`group/logs/dependencies-and-isolation.log`。原生端点链使用真实 Python 和 Rust 网关、合成 provider、独立本地 TCP 端口。测试 fixture 在仓库外只放在本步骤目录。

## 原始验证索引

以下 `D=T/B/session`，`G=$D/group`。Python 源通过 `git archive 3969411147d84ad89946a90a1cc1a3e16a94dc95 libs/core libs/wing-probe libs/wing-sdk uv.lock` 解包到 `G/py-src`。`verify.sh` 使用独立 PID、网络和 proc namespace、专用 HOME/WING_HOME/TMPDIR、loopback、普通 UID、零 capabilities、跳过编排身份注入、离线 Cargo 和 jobs 2。`probe.py` 为每次原生网关创建独立合成目录和端口，防止持久化交叉。锁定依赖版本逐项见日志。

| 命令 | 原始日志及结果 |
|---|---|
| `bash "$D/verify.sh" <CPython 3.12.13>/bin/python3.12 -IBu "$G/probe.py"` | `python-final-probe.log` 和 `python.facts`。真实 HTTP、WS、列表、provider 和历史基线 |
| 同一命令追加 `$G/before-wing-gateway`，该二进制由 3c8 `cargo build --locked --bin wing-gateway --message-format=json` 复制 | `before-build.log`、`rust-before-probe.log`。审查发现的原生行为差异 |
| 3c8 仅加探针测试时 `bash "$D/verify.sh" cargo test --locked -p wing-gateway session_http_list_actual_frame_bytes_include_literal_del -- --test-threads=2` | `before-list-test.log`。只读到 reset 52 字节，预期 8 MiB |
| `bash "$G/run-rust.sh"` 中 `cargo test --locked -p wing-gateway --lib --no-run --message-format=json`，复制测试二进制再 `verify.sh "$G/after-lib-tests" session::http --test-threads=2`，另筛 `platform::ws` | `after-test-build.log`、`after-session.log` 49 通过、`after-ws.log` 49 通过 |
| `bash "$D/verify.sh" cargo build --locked --bin wing-gateway --message-format=json`，复制二进制并以 `$G/after-wing-gateway` 参数重跑同一个真实探针 | `after-build.log`、`rust-final-probe.log`、`after-wing-gateway.facts` |
| `python3 "$G/compare.py" "$G/logs/python.facts" "$G/logs/after-wing-gateway.facts"` | `python-rust-comparison.log`，49 项一致 |
| `bash "$D/verify.sh" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` | `after-clippy.log`，通过，三条既有 manifest 未用依赖警告 |
| `bash "$D/verify.sh" cargo fmt --all -- --check`，`python3 -B scripts/ci/comment_budget.py`，`git diff --check 3c8fafbb865439ae8a452624a6e9ebf9f12eba17..HEAD` | `after-fmt.log`、`after-comments.log`、`after-diff.log`，全部通过。`after-commit.log` 保存钩子结果 |

## 合流交接和风险

此提交范围内归结架构 B1、B2 与正确 B5。`Inbound::IntegerLimit` 仍是现有 WS 调用接口，用于两个 Python 解码运行时失败，线协议均为异常断开且身份清理。平台内部 reason 当前仍写 integer，连接归属可在合流时把该内部日志改为同时表达整数与深度。新解析工作仍沿原 Tokio offload，整组架构 S5／正确 S1 的通用 blocking scheduler 和连接任务生命周期归连接及接线执行者。结构相邻值基于任务锁定 Linux x86-64 真实运行口径。若基线依赖或部署栈更新，使用同一探针重新核边界。

整组合并后需接线执行者跑全包与覆盖率，并继续其归属的重订发布身份、Aside writer 回执、C 原生投影及 HTTP/WS 传输依赖边界。C 移除最后生产调用后清理 `session/http/budget`。本提交保留原公开协议形状、WS 调用入口与依赖/锁文件，实际回归路径已送齐。
