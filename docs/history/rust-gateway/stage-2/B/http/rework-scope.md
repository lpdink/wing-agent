> 来源 `T/B/http/rework-scope.md`，原件第 1–1 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

本轮独占 platform/ 除 ws/，main.rs。负责架构 S3/S4、正确 S5/S6 B 平台部分。日志正常线程和双线程启动失败、启动前已有真错可见、保留正常日志策略与输出，NSS 与 holder 读限/展示长值边界，真错误及故障注入。D 原生 config、provider 等另列交接，Cargo 解析依赖不改。保留原有握手、错误和协议。
