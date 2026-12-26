> 来源 `T/Xin/handoff.md`，原件第 1–21 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xin 入站 HTTP 交接

产品锚点 `14ebaec0f1e65fd260a773cb4493f4b67b59de97`。本轮交付为仓库外独立 Git 取证，产品树干净。机制表列出各项待决依据，产品边界继续由用户决定。

| 输入 | PY | R0 和冻结树 |
|---|---|---|
| 150 项请求头，真实 Bearer 最后 | 200 | 431 |
| 425,984 B 字段值 | 等终止字节后 200 | 提前 431 |
| 65,534 / 65,535 / 65,536 B HTTP request-target | 200 / 200 / 400 | 200 / 414 / 414 |
| trailer 含 17,000 B 字段值，单个 17,002 B extension，累计 8,192+8,192 B extension | 422 Settings 业务校验 | 422 读体失败 |
| 101/150 个短 trailer | 422 Settings 业务校验 | 422 读体失败 |
| 24,577 个不同短头，约 270 KB | 200 | 431。直接类型复现到第 24,577 个字段触发 `HeaderMap` 表示失败 |
| 65,535 / 65,536 B 单字段名 | 200 / 200 | 200 / 431 |

Hyper 的默认头槽、聚合读拒绝、trailer 与 extension 配额可以在原解码器内部单独处理。公开 `Builder` 只有有限阈值参数且多处联动。`Uri`、`HeaderName`、`HeaderMap` 仍是 Axum 和共享客户端裸用的请求类型。独立 Rust 夹具证明 `httparse` 已完整读取超出表示边界的字段和目标，`HeaderValue` 可完好保存 425,984 B。锁定依赖图显示共享替换涉及 `wing-api-client`，代码和独立编译负控显示两个来源的 `Uri`、`OnUpgrade` 需要新的表示及升级连接接线。以已授权范围内的现有 API 无可合入修复。

门禁全部通过。包括两版 Rust locked build、冻结树 123 项平台和 4 项入口测试、4 项独立表示验证、格式、Clippy、diff check 和注释预算。入站生产行覆盖 189/207（91.30%）。真实网络验证普通鉴权、坏头 400、两条 pipeline 的鉴权归属、WS 升级、529 个在途响应、慢流、断开取消和 Linux errno 98/24。

复跑方法、边界代码路径和各原件索引见 [夹具](fixture/facility-notes.md)、[机制表](decisions.md)、日志（`logs/`） 和 [台账](ledger.md)。

唯一只读正确性审查 SID `〔会话标识〕`，长等成功与自动 done 对账。审查确认现有范围内的产品阻塞，修订后的证据 Git SHA 见台账。追加实测核对了锁定 PY 向 ASGI 交付完整长字段、查询和 trailer，Rust 的超界交付仍待修。R0 与冻结树在同一连接、握手与首个 masked Ping 一次排入 TCP 时保有首帧，101 后正常 Ping 在三版都通过。保持单次审查。 [审查报告](review.md) · PY 元数据（`logs/py-metadata-final.log`） · 冻结升级（`logs/frozen-prefix-final.log`）
