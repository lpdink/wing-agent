> 来源 `T/Xhttp/handoff.md`，原件第 1–35 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xhttp 可合入交付

- 工作树 `refactor/rp-Xhttp`，入口 D `c8d85cc0ded818ab77f460deb45829c722764291`。
- 接线 `e794edb7059e0b0a52225ebb398273b74f866c9e`，退修 `51992ecb51036ec18aa5f8d8ec176c1d7696992c`。顺序合入两提交。范围为 `Cargo.lock`、Gateway manifest、Provider HTTP/1 传输及相关单测。没有供应商代码副本，依赖锁定版本保持原样。合入时与配置组在 `Transport::new` 的数值解析接续，`Client::new` 当前接收 `max: u64`。
- 唯一正确性审查冻结首提交，Reviewer `〔会话标识〕` 自动 done 已对账。审查列 7 B、7 S、2 N。逐项处置见 [审查处置](review-disposition.md)，机制见 [决策表](decisions.md)，原报告见 [Reviewer 报告](review.md)。

## 可复核结果

- 对照真实网关 HTTP/WS 的 101 额外响应头、显式 23 个连接淘汰、12 秒无调用的惰性过期、null 100、显式 1、Anthropic EOF、热重载。PY 与修后结果一致。D 宽头重试两次仍失败，socket 23 被复用，空闲连接约 9.6 秒主动关闭。
- PY 与修后各通过 13 个证书和代理场景。通过真实 TCP 证明 SOCKS 默认端口、握手 5.4 秒、HTTPS 代理 ALPN、连接凭据边界、NO_PROXY、拒绝不受信任/错名证书、证书文件优先于目录、TLS abrupt EOF 与固定长度截断的分支。D 在上述特殊路径的反例另存。PY 与修后七个 SSE 解压场景均一次通过。
- Provider 域 89 项通过。含真实 2000 个上游请求、第 2001 个等待、独立余位授予、写超时/真实 I/O 失败、65,535 字节请求端点、两代池和错误体重试后的验证事实。独立网络/PID/HOME/WING_HOME/session 根，Cargo jobs 2。
- locked build、域单测、fmt、Clippy、`git diff --check`、注释预算通过。Clippy 仍显示原 manifest 的 `image`、`tokio-stream`、`tracing-appender`、`walkdir` 未用依赖提示。最终 Provider 生产行 4436/4867（91.14%），函数 89.07%，区域 87.94%。证据见 门禁（`logs/final-gates-status.log`） 和 覆盖率（`logs/coverage.log`）。

## 待决边界

- R1 公开 2000 并发探针在独立 D 树的会话创建入口收到 503 `agent history live window capacity exhausted`，未触及 Provider。PY 公开探针 2000/2001 通过，Rust 真实 TCP Provider 域断言通过。等入站/历史域合入后以同一公开探针补全证据。R1 原件（`logs/r1-pool-default.log`）
- 未设置 `SSL_CERT_FILE`/`SSL_CERT_DIR` 时保留 D 平台证书库和严格校验。锁定 Python 默认 certifi 快照与平台库的根集合不同。显式文件优先已验。原生目录解析、非 Linux OS 代理发现和完整 h11 宽松语法未声明逐字节等价。锁定 Python 未加载 Brotli/Zstd 解码器。两代客户端和其他 reqwest 用户仍从原锁定依赖编译。
- 当前 `ProviderConfig.options` 的 >u64 数值与重试宽值由相邻组接线。用户授权的超时、队列配置、业务解码、协议帧、鉴权和重试次数无需为本组改变。没有部署、push 或 PR。

## 命令

在 `rp-Xhttp` 执行。`run-probe`、`run-tls` 和 `run-isolated` 各次新开网络/PID 隔离与清洁环境。所有记录和 fixture 在本目录。环境自带的 Cargo 构建目录重定向把中间产物放入 `~/.cargo/targets` 下的项目标识目录，显式 `build.build-dir` 被工具链忽略。独立 D fixture 对应 `d-http-phase.hd2EAh-5c683e1a`。Registry 供应商源码及旧组证据未写。

```text
X=T/Xhttp
"$X/verification/final-gates"
"$X/verification/run-probe" py response-headers
"$X/verification/run-probe" d response-headers
"$X/verification/run-probe" r1 response-headers --binary "$PWD/target/debug/wing-gateway"
"$X/verification/run-probe" r1 pool23 --binary "$PWD/target/debug/wing-gateway"
"$X/verification/run-probe" r1 idle --binary "$PWD/target/debug/wing-gateway"
"$X/verification/run-probe" r1 pool --limit null --active 100 --binary "$PWD/target/debug/wing-gateway"
"$X/verification/run-tls" r1 --binary "$PWD/target/debug/wing-gateway" --cases direct,connect,tls-proxy,forward,no-proxy,untrusted,hostname-mismatch,no-proxy-star,no-proxy-port,socks-default,ragged-eof,ragged-truncated,file-before-dir
"$X/verification/run-d-phases"
```
