> 来源 `T/decisions.md`，原件第 1–4 行。历史材料仅供参考。 · [总览](../README.md) · [来源清单](../SOURCES.md)

# 单一决策表，分域填报
字段为 ID | Rust 位置和执行链 | 对象/单位/作用域/生命周期 | R0 满载行为 | PY 路径+证据/具体交错及不变量 | 删除/拆分/保留/待决和理由 | R0/R1 验证和风险。每责任组在自己 T/组/decisions.md 按此表汇总，Manager 汇合成整表并核查叠加与遗漏。禁止写其他组文件。
A 独立实测 PY/R0/Go/R1、黑盒、验收与容量，同一 PY scripts/capacity 不改。B 独占 crates/wing-gateway/src/platform、boundary、session/http、session/api.rs、main.rs、lib.rs（跨域根依赖预先留交接），含 HTTP、WS、路由、帧、列表传输、编码压缩、启动。C 独占 session 余下、agent/、storage/ 含 owner、history、inbox、列表实现、ReAct、SQLite。D 独占 config/、provider/、tools/、services/。Cargo 及锁文件跨域先列需求，专职 〔执行身份〕 处理。所有组追到边界另一侧，列清接线需要。
保留依据以具体行为为准。PY gateway/frames.py 的8MiB出站分片软阈值及16MiB单帧硬限，大事件完整分片重组。gateway/server.py 的128MiB是每连接待发事件字节，不得扩为全局/连接数/条数。Provider max_connections 默认2000，null、显式值按 PY。审计和日志排队策略逐项核对。操作系统真实失败正常返回。不得把偶然单核饱和当策略。
