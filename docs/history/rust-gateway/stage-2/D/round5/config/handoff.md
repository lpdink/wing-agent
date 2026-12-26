> 来源 `T/D/round5/config/handoff.md`，原件第 1–22 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# Fleet 普通上游响应第五批交接

产品 `44562e4b166291e3ea8d2415332e04e8a989cde8`，直接父 `b903071aa789558e7da4205fe176a073fe834d96`。三个文件只在 `crates/wing-gateway/src/config/fleet/`。冻结设施 `05567bb748c7b5145ddc3cfe542c7192654ada44`，原编号、逐案结果、源与命令见 [decisions.md](decisions.md) 和 [ledger.md](ledger.md)。

## 结果

- 64 KiB 保留为物理 socket 读批。真实 70 KiB 单字段和两个合计超 64 KiB 的少字段在 PY、R0、返修均 200，入场 502。先交付恰 100 KiB，下一批补完整终止则 200，继续未完则 502 及同 target WS 退役。
- Xin 98,339 B 原 LF 样本与散布不同值的 32,768 同名项均逐值按序透传，正文 `x` 完整，同 target 的 WS 保持。R0 与入场均 502。第三批将该样本归为 `HeaderMap` 表示必败的判断已由源码和实网推翻。真实失败原因分别有 Hyper Exact 读上限、有限槽及总行数预留。实际终端 writer 能交付这些重复值。
- Hyper 公开客户端接口缺自定义头 parser 的入口。Fleet 复用原 `ResponseWire` 的 TCP 分批、HTTP 事件与 chunk/trailer 判据，在同一 lease 中先流式写请求，再读真正的头和正文。HeaderMap 只按实际字段追加，不给 Hyper 拼一个删掉原字段的代理头。保留同 target 100+1、异 target 进展、body/取消、早应答、连接复用与淘汰、真实 framing 错误、103、101 与 CONNECT、WS 尾帧及关闭路径。确切运行目录列在决策表。

## 待接线

- 仍有真实 `HeaderName::from_bytes` 的 65,536 B 失败。65,535 B 字段名两版 PY/Rust 正常，65,536 B PY 200 而返修 502。同样，`HeaderMap::try_append` 的不同名称索引和 B writer 的表示仍存在，跨名称完整顺序有赖将来端到端有序字段接口。B 入站属外域，保持既定入口；本次修复的 32,768 **同名值**已在现有出站结构直通。
- 锁定 EPIPE 故障注入的已有回环上游 409，两端网关仍 502。保有读端的独立 HTTPcore 对照能读到 409，须在此边界区分真正失去读端与仍能读。当前保持写失败，不在 Fleet 自动重试或吞错。B WS 的环境入口语义归前轮交接。

## 命令和门禁

`verification/README.md` 和逐案 `command.txt` 可复跑。示例 `$V/run-fleet.sh "$P/.venv/bin/python" "$G" "$OUT/probe" head-repeat --head-profile fixed`。普通响应的另三项 `head-wide`、`head-order`、`head-incomplete` 走相同入口，R0/PY/入场通过切换 binary 与 `--head-profile`。Cargo 使用 `--locked --jobs 2`。`logs/{build,config-test,clippy,fmt,diff,comments,commit}.log` 与 `logs/full.log` 保留标准输出。这里的 Fleet 回归只对本次应用层与真实代理路径下结论。

最终全包门禁通过，库 1199 通过、5 忽略，入口 4 通过；配置域单独 106 通过，严格 Clippy 退出 0。原失配、真实错误和不同发布阶段观察都保留在新材料目录。全包原始输出（`logs/full.log`）

独立 LLVM 插桩配置测试 106 项全过。Fleet 生产映射行 2548/2836（89.84%），本次两个含映射行的生产改动模块 508/548（92.70%）。统计仅限 Fleet 所列模块和剔除测试后的生产映射行。覆盖原件（`coverage/summary.log`）
