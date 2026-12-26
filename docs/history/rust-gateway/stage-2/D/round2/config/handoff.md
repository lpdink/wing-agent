> 来源 `T/D/round2/config/handoff.md`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/config Fleet 第二轮交接

产品 `0a5bfa12af2220e2820ae066eeccd0b3dd1233f8b` 直接接在 D+B `9e39af82ff9666dd13209277ace1d085657c6ef0`。六个文件均在 `crates/wing-gateway/src/config/fleet/`。材料内独立验证仓 `verification/` 的冻结提交为 `8f6c31df7afcb4ce074a043653609ac414572c00`。原 SID `〔会话标识〕` 沿用，既有审查原件与旧结果保留。逐项和原编号见 [decisions.md](decisions.md)。

本轮在上游 WS 握手与拒绝体的原始读端沿用三个 Python 环境值。合流版在设置 40,000 项时仍拒绝 32,769 个附加头，返修版取得 101 并原样收 WS 首帧。WS 拒绝体恢复 Python 的 chunk 与 trailer 单行校验，接受合法累计扩展超过 Hyper 16 KiB 的输入。两侧各自在转发应用数据前先处理同次接收批的控制帧。实际 12 MiB 数据令目标端背压，上游同批匹配 Pong 能继续下一轮 Ping，恢复后数据和尾帧完整。独立关闭期限、坏 Pong 1011、应用停机 1012、下游 16 MiB 判据均通过。标准构建、97 项 `config::` 测试、Clippy、fmt、diff 和注释预算通过，构建使用 `--locked --jobs 2`。

A2 原具名第 129 连接与大 Wake 从 R0、PY、合流到返修版用同一套断言新跑。返修版 129/129 活跃、两条边界业务完成。9,437,212 字节大源与 23 字节小源均交付一次，真实目标模型各调用一次且重启后仍为 `done/1`。真实 settings 保存变更预期 Fleet 主机，备份逐字相同，旧指纹 409。真实 HTTP 上游截断用例让同一 target 的另一个 WS 收 1011。`final-a2/summary.json`、`final-settings/run.log`、`final-stream-error/run.log` 保留原始证据。

## 待接线的最小反例及归属

- B HTTP ingress。对 `/api/health` 和 `/m/worker/trailer` 发送 Host 与 100 个 `x:`，HTTP 请求合计 101 项。合流原始和本轮均 431，Fleet 假上游未收到被拒输入。100 项和 Python 的 101 项均 200。B `platform/http.rs::serve_connection` 沿用 Hyper http1 默认 100 项。使入口采用锁定 Uvicorn/h11 的未完成事件字节语义，文档保持原请求字段和错误策略，使用 `*-ingress/run.log` 分层验收。
- Fleet 普通 HTTP 响应表示。请求只带 Host，假上游发 `Content-Length: 1` 加 32,768 个 `x:`、完成终止空行并发 `x`。头共第 32,769 项，PY 200 保留全部重复字段与正文，合流及返修 502。另有 105 KiB 未完成头两端 502。需要 B 与 D/HTTP 接线上游解析、成组原始头及下游编码，不能停在 `http::HeaderMap` 的 32,768 结构边界。原生重复头、顺序、状态和正文，以及合法性检查和分阶段读取必须完整。`*-parser-min/run.log` 和 `*-parser/run.log` 为证据。
- Fleet 普通 HTTP 分块。最小证据组一在五个合法一字节 chunk 上各加 4096 字节扩展，Python 200 完整 `xxxxx`，Rust 200 先发送 `xx` 后流断。Hyper `proto/h1/decode.rs::read_extension` 的累计限为 16 KiB，`Frame` 已失去原始 chunk 线路。组二先发送 `data` 并由客户端确认，再给 32,769 个短重复 trailer，Python 结束正文，Rust 停在部分流。真正有定长截断时两端仍保持 200 和已发前缀、终止错误，并撤销对应 target。需在承载原始数据的低层维护 h11 未完成事件字节判据和正确终止，不能在已解码 body 补回数据。见 `final-{chunk-http,trailers-http,stream-error}/run.log`。
- HTTP 先写错误仍有上游响应。`write-fault.c` 只拦网关进程向合成回环上游写已知标记的后半段，注入一次 EPIPE，读端未由夹具关闭。同一条 socket 的上游已先完整发送 409/`kept`。真实网关默认依赖两边都观测 502，`httpcore-write.py` 则证明 HTTPcore 的单独 `WriteError` 一旦保有读端就确实读取 409。Hyper `dispatch` 目前整体结束，上传门仅解决合规正常阶段。若要接通后者，需要独立可终止的上传驱动、允许继续读取的 I/O owner，把未完成传输标记为不可复用，区别上游写错误与下游断连，同时保留正常上传完成或失败前的顺序。这需要底层接口，当前 scope 交后续 D/HTTP 与 Cargo 协调。见 `*-write-error`、`logs/httpcore-write.log`。
- WS 跨不同 TCP 批次。`batch-split` 在对端已经收到 12 MiB 帧头、保留背压后才单独发匹配 Pong，PY 在上游默认流控尚未触发时继续到第二个 Ping，返修版因应用帧阻写不继续读下一批，上游得到 1011。要完整接线须保有 websocket **帧**级读流控和协议控制帧进展。Tungstenite 公共流产出已重组 `Message`，看不到 Python `Assembler` 的碎片帧水位。不能以应用消息条数近似来新设策略。已实现同批语义，原有每侧超时保持。`py-batch-split/run.log`、`final-batch-split/run.log` 确认残差。
- 启动 NSS。无 HOME 且 `getpwuid_r` 所需空间超过 `dirs-sys` 单次 `_SC_GETPW_R_SIZE_MAX` 缓冲时，Rust `config::boot` 在 Fleet 初始化前失败，PY 能启动。`nss` 只为分层验收给该启动 lookup 可装入的合成记录，Fleet 线程仍使用高 UID 及 5010 字节用户名并重复收到 ERANGE 后成功解析 `Include ~用户名`。启动层可复用已有 passwd 可增长读法，由 config 非 Fleet 归属接线。`final-nss-boot/run.log`、`py-nss-boot/run.log` 和 `final-nss/run.log`。
- WS 环境异常值。基准在模块导入采用 Python `int`，本轮 Rust 在握手前读非负机器字长整数；负值、极大值以及非法输入错误时点还不同。正常默认值与显式三个配置均有真网关对照。若接线需明确启动的环境错误语义及输入表示，保持既有 Python 限制，禁止扩大别的业务门。

## 复验

`verification/README.md` 含命名空间入口、单案命令及原设施来源。`final-*` 每案保留网关哈希、验证 SHA、命令和退出码。`logs/binaries.sha256` 还保存独立合流基线重新构建产物和 R0 原二进制的哈希。标准门禁日志为 `logs/final-{build,test,clippy,fmt,diff,comments}.log`。原复验 `review_probe.py` 实测空早响应池、连接复用与淘汰、CONNECT、尾帧顺序及碎片 1009，同时保留深 YAML/JSON 依赖拒绝证据，由并行配置线负责该非 Fleet 项。

四档原 `probe.py` 均取得各自原断言。`logs/old-probe-r0.log` 保留第 101 个 HTTP 503、33/129 个 Fleet WS 503 与刷新拒绝。`logs/old-probe-{py,merge,final}.log` 保留同隧道 100 活动加真实等待/取消、独立隧道、单隧道 33、六隧道 129、远端超 16 MiB、24 个刷新全 200、原设置尺寸及进程回收。
