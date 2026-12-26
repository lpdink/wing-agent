> 来源 `T/D/config/group-fixes.md`，原件第 1–49 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/config 整组双审返修

原执行 SID `〔会话标识〕`。整组双审基线 `b601787adb3258bf5029fb66f7e43a089d69e12d`，唯一产品提交 `88df13132b8a890026c890892752fb36492ff354`，直接父提交为已审基线。验证库 `verify/` 冻结在 `214c0575d428632dd3a0884658e888df2d2dbef8`。核对 `../correctness/report.md`、`../arch/report.md` 和 `../verify/handoff.md`。产品差异 13 个文件，均在 `crates/wing-gateway/src/config/`。未派工或发起复审。

## 正 B5、架 B3，单图配置

- schema 归一化保留 `image_max_bytes` 的全部正 `u64`、缺省和 `null`。负值和零报原字段错误。`Snapshot` 将整数的 JSON `Number` 原样投影到 `ProviderConfig.options`。只扩大此可精确消费的字段表示范围。
- `group/partial-{py,rust}.log` 经公开设置保存、读回、手工重载核验 `null`、0、-1、`2^63`、`u64::MAX`、`2^64` 和 409。拒绝保持主文件及已有备份原字节。两边均接受到 `u64::MAX`，仅 Python 接受 `2^64`。
- 联合验收使用本材料临时归档源树。以 config 产品 SHA 的所有文件为基础，仅把 Provider 目录取自同父提交、已交付的 `82ad0a9657fde80ded139126bf050be115507722`。核对两个目录和 `Cargo.lock` 的 blob；组装无 Git 提交。`group/joint.sources`、`joint-build.log`、`joint-gateway.sha256` 绑定实测产物。`group/image-{py,joint}.log` 用真实网关公开 API 保存、激活、重载，实际上传同一张 69 字节 PNG，再经 Gateway WS 发起真实模型请求。`null`、69、`2^63`、`u64::MAX` 在上游收到完整、逐字节相同的 PNG；68 在上游收到单图限制占位。每案只调用一次上游。已确认 Provider 同组精确消费，与产品祖先无关。
- `2^64` 以上整数与 B `RetryPolicy` 的重试计数和时间表示留跨域。旧 `wide/py.log` 与 `wide/final-r1.log` 复现 `max_retries=4294967295` 和 `max_retry_delay=2147483648.0` 的实际运行差异。需要精确业务数值贯通 settings、有效快照、改写、Provider 及原 retry notice。

## 架 B1，Fleet WS 生命周期

- 锁定 Python `websockets` 17.4 `asyncio/connection.py` 实现上游 20 秒 Ping、匹配 Pong 的 20 秒期限；Fleet `gateway/fleet/routes.py` 设上游 `close_timeout=1` 和 `max_size=None`。Uvicorn 0.55.0 的 `websockets_sansio_impl.py` 实现下游 20/20、应用关闭 10 秒及停机 1012。每侧保活由配对连接拥有。上游从 Ping flush 后计时，下游从发送尝试计时。各侧只匹配自己的 Ping payload；正常数据顺序与 Close 原理由原转发方向保持。下游的 16 MiB 入站消息上限沿用 Uvicorn，远端仍不限。
- `group/compare-{py,rust}-ws.log` 使用原始 WS 双端 socket。匹配 Pong 经过两轮保活后仍可双向传二进制；上游错误 Pong、下游错误 Pong、下游完全无 Pong 均导致 1011。上游先关闭时，下游等两秒仍可发确认。真实 `/api/shutdown` 收到空原因 1012。已审基线在两秒的下游 Close 等待中提前 EOF，见 `group/compare-before-ws.log`。`group/review-{py,fixed}.log` 复跑收到大帧首部再切上游的屏障，确认大数据、尾部文本及 Close 原码按序交付，并复验下游分片累计超过 16 MiB 后 1009。配置域单测覆盖双向实际写阻塞超过 15 秒后恢复完整数据。
- 极端写背压时控制帧的时序仍有依赖差。`Peer::next` 由同方向数据转发异步驱动。一个应用帧被另一侧 socket 写阻住时，后续同源 Pong 只有恢复读取后才被 Tungstenite 处理。Python 上游 `ClientConnection.data_received` 和 Uvicorn SansIO 先解析本次 TCP 批次里的控制帧，再让应用消费入队数据；基准随后按各自流控暂停。具体待验交错是同个 TCP 批次的应用帧与匹配 Pong，前者把另一侧写卡过 Pong deadline。当前网络回归证明可写两侧、15 秒慢写和大尾帧；这一个超保活期限的批次交错未端到端证明。若接续，需保留 Python 协议批次、原读取流控和数据先于 Close 的语义，避免新应用配额。

## 正 S2、架 S2，早响应与解析

- 锁定 HTTPcore 1.0.9 `_async/http11.py` 先发送请求体，再读取响应头。Fleet HTTP 每条物理连接由 `UploadBody` 标记末帧和底层 flush 释放反向读，空上传直接读取。没有资源配额；此同步只防止 Hyper 在上传未完时先给出状态和正文。发送请求、响应体和取消仍归同一租约。
- `group/partial-{before,py,rust}.log` 的上游在只读到 `a` 时，写出声明九字节长的 200 与首五字节 `early`，保留读端等 `bcd`，随后发送尾部 `tail`。已审基线在上传结束前给出响应，Python 与返修版均等读完四字节上传后才向客户端交付 200 和 `earlytail`。另一条连接上传完成、上游等待响应头期间，客户端实际关 TCP，真实上游读到 EOF。原空早响应满池、合法 CONNECT、idle checkout/expiry/eviction 和合法 trailer 终止的对照均保留。HTTPcore 捕捉独立上游 `WriteError` 后仍尝试读响应；Hyper 驱动写错时可能终止 exchange，如 `hyper-1.13.0/src/proto/h1/dispatch.rs` 的 `poll_write` 错误传播。这个路径仍需低层分离读写错误并用故障注入验收。关闭客户端造成的上传失败和连接释放已有实测。
- `WEBSOCKETS_MAX_NUM_HEADERS`、`WEBSOCKETS_MAX_LINE_LENGTH`、`WEBSOCKETS_MAX_BODY_SIZE` 沿用默认 128、8192、1,048,576 和显式设置。`group/compare-{py,rust}-env.log` 以 160/256/16 验证 130 个额外头可通过、300 字节额外行和 32 字节拒绝正文失败。设默认值时同一 130 额外头不通过。已审基线带显式 160 设置也返回 502，见 `group/compare-before-env.log`。Rust 目前按握手读取宿主环境，Python 在模块导入读取；非法/负值与超机器字长整数的错误时点和表示仍有差异。
- 公开协议夹具只走隔离 loopback。`fleet_group.py parser` 写 32,769 个重复的 `x:\r\n` 和单字节正文，两条网关公开输出分别是 200 保留所有重复报头和正文、502。另一路 105 KiB 未完成头两边 502。`group/representation-h11.log` 固定读边界 64/32/32 KiB 级，证明 h11 以每次读后的未完成字节量裁决，131,114 字节完整头包含 32,770 项。Rust 的 32,768 是 `http::HeaderMap` 的存储表示；B 下游响应也使用该容器。需以可表示完整重复头的形式跨上游解析与公开响应；只改 Hyper header 参数无法移除此差异。
- 普通有合法 trailer 的 HTTP chunked 响应两边均 200，正文 `data`。WS 拒绝体仍有单独形态差：设行长 256，`fleet_group.py chunk-line` 和 `trailer-line` 分别写出 300 字节 chunk extension 行与 300 字节 trailer 行，正文均一字节。Python 502，Rust 429，见 `group/compare-{py,rust}-{chunk-line,trailer-line}.log`。websockets `http11.py::read_body` 对 chunk 行调用 `parse_line`、对 trailer 调 `parse_headers`；锁定 Hyper 在解码 body 时已抹去原始 chunk 行，`Frame` 不保留这些原始行。后续须在共用低层读端保留原始线路或替换 Fleet WS 该段 HTTP 解析，保留 Python 有效计数/行长/正文规则，避免再添另一套阈值。B 上游容器/下游传输及 B 共享 logging 策略独立交接。

## 正 S1，发布与后置结算

- 写入事务持有指纹检查、备份、文件原子替换和运行时新代就绪、Provider/Auth/配置快照原子发布。发布后先按顺序登记结算票，再释放写锁。Fleet、会话资源、日志以及通知可挂起，下一次写盘及发布可独立前进。结算 FIFO 避免旧日志与设置回执覆盖或越过新一代；无队列容量。settings 递增写入代次，旧失败与清理只更新属于其代次的诊断。Fleet actor 对旧协调命令按当前已发布代次跳过，从而不会在较新的 refresh 后重新装入旧主机。已有 actor 退役/join、target 身份和生命周期同步继续负责资源归属。
- 真实 TCP `tcp_save_publishes_the_next_generation_while_previous_fleet_work_is_pending` 在 A 已发布、Fleet 工作暂停时启动 B，确认代次到 3、B 已落盘、B 的备份为 A、两个事件仍待结算。断开 A 再释放，按指纹检查各一次、顺序正确。另一个确定性交错暂停 A 事件，确认 B 可提交且推进有效快照，之后按原顺序通知。原 TCP 取消测试仍核验旧指纹 409、取消后继续执行和 shutdown drain，原磁盘外部替换测试核验备份恢复，平台入口测试核验在途 HTTP/WS 使用原准入代次。

## 正 B7、架 B3，共享值表示

- settings 先通过 `RawValue` 完整验证 JSON 结构，再按 catalog 只构建已知 object 字段。typed list/map 递归投影。freeform 及真实使用值使用原 `Value` 解码，已有磁盘未知扩展仍由 emit/graft 保留。公开设置发送 160 层未声明字段，Python 和 Rust 均可保存；`settings_accept_deep_unknown_fields_after_full_json_validation` 测 512 层 root/provider 丢弃字段及同一输入语法错误 422，拒绝时原文件未改。
- `group/review-{py,fixed}.log` 已复跑原冻结对照。`providers[0].extra_body.custom_nested` 放 135 层合法 JSON 时，Python 保存激活，Rust 拒绝。六级、每级十个前级引用的合法 YAML alias DAG，Python 重载成功，Rust 拒绝。原 `review-final{,-py}.log` 及 `review.md` 还独立复现有效 135 层 YAML。锁定 `serde_json` 1.0.154 的默认 128 递归及无任意整数、`serde_yaml_ng` 0.10.0 的硬 128 层与 `events.len()*100` alias jumps，都位于真实使用值路径。保留失败可见性，避免把精度丢失的值交给运行时。跨域需支持深树的栈安全构造、遍历、比较、析构、YAML 共享引用、备份与回读验证，并统一工具/历史/公开 JSON 数值表示。

## 门禁与复验材料

`group/product.sha`、`group/gateway.sha256` 绑定独立产品。Cargo 全部以 `--locked --jobs 2` 运行。`group/verified-{build,test,clippy}.status` 均 0，配置测试 96 通过。`cargo fmt --all --check`、`git diff --check HEAD^ HEAD`、`group/verified-comments.log` 和提交钩子通过。Clippy 有基线已有的四项 manifest unused dependency 提示。`group/` 保留已审基线、早期夹具失败及最终日志，三份二进制分别有 SHA256。构建与运行仅用材料副本和临时 loopback、HOME、WING_HOME 与会话目录，真实数据和网关不参与。

以 `M` 指向本目录、`G` 指向所验网关、`PY` 指向 `$M/py-baseline/.venv/bin/python`。各探针均置于 `unshare -Urnpf --mount-proc bash -c 'ip link set lo up && exec "$@"' probe ...` 中。Python 版 Fleet 增加 `--python-baseline` 并使用已归档 venv 的 `wing-gateway`。

```text
"$PY" -B "$M/verify/fleet_group.py" http "$G" "$M/group" "$M/group/recheck-gateway.log"
"$PY" -B "$M/verify/fleet_group.py" ws "$G" "$M/group" "$M/group/recheck-gateway.log"
"$PY" -B "$M/verify/fleet_group.py" env "$G" "$M/group" "$M/group/recheck-gateway.log"
"$PY" -B "$M/verify/fleet_group.py" parser "$G" "$M/group" "$M/group/recheck-gateway.log"
"$PY" -B "$M/verify/review_probe.py" fixed "$G" "$M/group/recheck-gateway.log"
PYTHONPATH="$PWD/libs/wing-probe" "$PY" -B "$M/verify/provider_image_group.py" assembled --binary "$M/group/joint-gateway" --scratch "$M/group" --gateway-log "$M/group/recheck-image-gateway.log"
```
