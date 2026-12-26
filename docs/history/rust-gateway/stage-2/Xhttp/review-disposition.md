> 来源 `T/Xhttp/review-disposition.md`，原件第 1–21 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# 冻结审查处置

审查对象 `e794edb7059e0b0a52225ebb398273b74f866c9e`，退修 `51992ecb51036ec18aa5f8d8ec176c1d7696992c`。按要求仅派此轮，退修未复审。

| 项 | 处置与验证 |
|---|---|
| B1 | 按 HTTPX 规则处理 `NO_PROXY=*`、IP、端口、scheme 和域边界。公开 IP wildcard 和端口回归都直连，未将请求交代理。D 旧反例独立保留。 |
| B2 | 按原目标 scheme 填 SOCKS 目标端口，省略代理端口用 1080。真实握手持有 5.4 秒，PY/R1 一次成功。TCP/TLS 各用原 connect 钟。 |
| B3 | 显式 `SSL_CERT_FILE` 优先于 `SSL_CERT_DIR`，外 TLS 代理协商 HTTP/1.1。真实证书和认证范围验证通过。默认 platform roots 与 certifi 快照的差异有意保留 D 行为，未声明为等价。 |
| B4 | close-delimited 实体允许 TLS `UnexpectedEof` 完成。真实 TLS abrupt EOF PY/R1 通过，D 失败。固定长度真截断仍拒绝且按原次数重试。 |
| B5 | 解码消费一个 wire chunk 并先交输出，下一次拉取才看后一 wire 边界。真实 OpenAI `[DONE]` 后坏边界与 PY 一次成功，单测逐拉验证前缀后再见真实错误，Anthropic EOF 仍经真实网关断言。 |
| B6 | gzip 大小写、组合编码及 deflate 按已锁 Python 实装，保留 CRC 检查和 gzip 完整 HTTP 实体的缺 footer 兼容。PY、D、R1 七场对照保留。 |
| B7 | TCP 解析后在同一 connect 钟内允许同族 250 ms 启动下一地址，首失败可提前补位，首成功取消其余。独立 TCP 夹具验证第一个 IPv4 pending、第二个实际建立。 |
| S1 | 头和 trailer 同用折行验证。修正 chunk-size 分号前非法空白和 20 位限制，使用原版本决定 keepalive。httparse 狭于 h11 的非常规控制字符为余下语法差异。 |
| S2 | POST 和 CONNECT 共用 upload 处理。真实 BrokenPipe 注入后读取 401 和实体，write timeout 单独由持有上游的 TCP 夹具验证。 |
| S3 | 去掉跨等待队首锁，在短状态锁内按顺序针对每个等待项完成授予。验证首项不运行时后项仍可领取第二空位，以及取消已授予时第三项继续。 |
| S4 | DNS/代理依据 authority，不再把整串请求 URL 转成 `http::Uri`。65,535 字节端点环回精确核对。 |
| S5 | 代理认证只在实际 proxy 路径写送，已知 Basic 值和口令进入请求 ID/4xx 摘要过滤。独立 proxy 脚本验证内层源站仅收到 Provider 鉴权。 |
| S6 | 保留原有不可恢复读取/截断的 Connect 类，真实格式和编码错误使用 StreamError。未完整错误体后成功的验证事实仍为 false，原重试预算与分类断言继续通过。 |
| S7 | 证书发生器改用隔离 `/usr/bin/openssl`，Python 就绪探针等待 loopback 进入可连接状态。13 个 TLS/代理对照成功。公开 2000 在 D 的 503 仍有边界，隔离 Provider 真实 2000/2001 测试通过。 |
| N1/N2 | 保留 Python 计量、真实错包失败、socket 单一所有权、同代租约、Registry 发布及 frame demand/retry ACK。 |
