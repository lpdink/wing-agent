> 来源 `T/D/round2/provider/decisions.md`，原件第 1–21 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/provider 第二轮增量决策

## 本轮接线

- **19（正 B5、原 18）** `max_retries` 为正时表示初始尝试之外的重试预算，负整数零次上游尝试。负延时仍按真实值通知，并像 `asyncio.sleep` 一样让出执行。`3.0 * 2**exponent` 先按二进制浮点规则求值，再应用配置上界。Python 在指数 1024 的整数转浮点处溢出，此前短的指数 40 截断已移除。物理 attempt 序号可以保持 `u32`，因为相同的 Python 边界会在其溢出之前结束。时钟装不下的等待分段计入原本的经过时间。现有观察、草稿丢弃、发布、ACK、睡眠与取消顺序由真实 TCP 及 WS 复验。 锁定 Python 数值证据（`logs/frozen-python-numeric-semantics.log`） · Provider 测试（`logs/gate-provider.log`）
- **20（正 B5、架 B3、原 15）** 仅在具名 Provider 数值字段解析保留的宽整数标记，设置 GET 及 Anthropic 请求分别写回原生 JSON 整数。输入对象同形的值不能伪造标记。磁盘 quoted 字符串与整数保有各自来源。连接限额大于 `u64` 时超过进程可表达的实际租约数量，原有短入队同步只对可达的 Python 配置连接数生效。单图引用大小是 `i64`，超过 `u64` 的正阈值仍精确保存在设置中，对该引用空间始终放行。现有 Keep-Alive `min(20, max_connections)` 语义落到 20。Transport 同文件的其他 HTTP/1 实现由 Xhttp 归属。Cargo 包声明和锁未改，`wing` 与 gateway 的锁定 serde_json 特性树归一化均为零差异。 精确端到端数据（`logs/frozen-provider-candidate/run.log`） · wing 特性（`logs/serde-json-wing-candidate.log`） · gateway 特性（`logs/serde-json-gateway-candidate.log`）
- **22（正 S1）** 设置保存仍经配置工作线程处理原子替换、备份、发布与后置结算。原取消夹具一次并行运行中挂起，GDB 显示单一运行时测试线程休眠。12 个请求在首次 poll 后可能已入 FIFO，逐个等待会让前序 future 拿不到轮询。本轮让测试同时驱动这 12 个已发起请求，保留每个 pending、409、唯一通知、备份、取消和 shutdown 断言。原并行失败及合流基线单跑的成功分别保留。 原挂起（`logs/final-test-config.log`） · 线程栈（`logs/settings-hang-backtrace.log`） · 基线单跑（`logs/baseline-settings-disconnect.log`） · 本轮通过（`logs/gate-config.log`）
- **23（D-config-21、D-r2-verify-5）** 正常启动在原阻塞配置工作中先读非空 HOME，再对当前 UID 调用 `getpwuid_r`。仅遇 ERANGE 扩容重查，查找真正缺失和系统错误仍见于公开启动日志。具名 `~user` 复用相同缓冲处理。 长记录 fixture（`logs/frozen-nss-candidate/summary.json`）

## 仍需的共享能力

| 合法反例 | 层级与影响 | 最小必要接线 |
| --- | --- | --- |
| `max_retries=18446744073709551616`，让第一次请求返回一个合法的 429 | PY 接受并能计算第一次带原预算的通知。候选拒绝该设置，原运行代继续响应。`boundary::Document` 的默认 JSON `Number` 不能表达该正整数；`ws/wire.rs` 的 retry notice 走通用值。即使 `18446744073709551615` 可原样发给公开 WS，旧 `wing` 的 `protocol/events.rs` `max_attempts: Option<i64>` 仍无法解码 | 先提供 Provider retry 计数与 WS JSON 数字的精确表示，再协调旧客户端镜像。业务计数、事件原值和客户端同时验证，不能靠 clamp、字符串替代或 Cargo feature 统一 |
| `extra_body.custom_nested` 为 135 层单项数组，核对设置保存与盘上 YAML 重载，再真实出网 | PY 三段保留完整 sentinel。候选设置 `decode_known` 对已知 freeform 子树回落到 `serde_json::Value`，`serde_json` 1.0.154 `de.rs:63` 的 128 深度拒绝；`config/input.rs::yaml` 经过 `serde_yaml_ng` 0.10.0 `de.rs:112/133/637` 的 128 深度。写盘对读、`YamlValue` clone/drop、catalog 投影和上游 `apply_options` 都牵涉实际树 | 需要栈安全的共享配置值构造、遍历、比较、释放以及设置/Provider 序列化。打开反序列化开关本身不能让回读、业务使用和释放栈安全 |
| `a: &a [x]`，`b` 至 `g` 各引用前锚点 10 次，`extra_body.custom_nested: *e` | 锁定 PY 保留共享引用并实际把消费的 10,000 个叶子按形状发往上游。候选 `serde_yaml_ng` 0.10.0 `de.rs:478–479` 按 `events.len() * 100` 拒绝。现有 `YamlValue` 是递归树，直接取消跳数门会强制展开共享节点及未知扩展 | YAML 读取需提供保留别名身份及循环语义的图，catalog、未知扩展保留、设置发射及真实 Provider 消费应按需要投影并迭代释放。原比例要保留作验收 |
| `extra_body.custom_integer=18446744073709551617` | 候选仍复现 R0/D+B 的有损路径。JSON 保存时已知 freeform 输入经过 `Value` 默认数字，真实上游收到 `1.8446744073709552e+19`，PY 收到原整数 | `extra_body` 需不混淆合法用户对象的类型化精确数字表示，同时贯通设置保存、回读、扩展投影和上游输出。此接口和深树表示应一同验证 |
| `max_retry_delay: .inf`、`-.inf` 或 `.nan` | 锁定 Pydantic 验证接受，候选保留有限浮点入口。负无穷或高指数遇正无穷时，原始 retry notice 可成为非有限数，现有 JSON `Number` 无表达 | 明确设置数值和通知跨协议的合法表示后验收。原件给出 Python 验证实测，未声称公开非有限回执有效 |
| 无 HOME，65,536 字节 UID 记录，走相邻路径 | 正常 CLI `config::boot` 已通过。B 的 `platform/startup.rs::resolve_paths` 及 tools 的 `tools/host/workspace.rs::roots` 是独立 `dirs::home_dir` 调用点 | 各自归属复用支持 ERANGE 的真实当前 UID 解析，采用同一冻结 NSS 夹具 |

旧 C 场景 `agent::tests::compaction::real_config_provider_compaction_loopback` 与 Aside 的 `real_config_and_provider_loopback` 在固定 D+B、候选的广范围 Agent 测试均失败。实际 RetryDelivery 屏障在 `agent/compact/tests.rs::PauseRetryFrames`，需在按序消费至实际 retry delivery 后挂起确认。Provider 本域保留消费边界。 固定合流 Agent（`logs/baseline-agent.log`） · 候选 Agent（`logs/test-agenttests.log`）
