> 来源 `T/B/ws/rework-scope.md`，原件第 1–1 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

本轮独占 platform/ws/ 除 wire.rs（归会话执行者，JSON）、boundary/{tools,event}.rs，以及 session/http/tests/resources.rs 仅 678 行关停码断言如需同步。负责正确 S1 WS 取消和调度、S2/S3，架构 S1/S2，核定 PY 同形线上行为并修复。未开始/已部分写入、echo 前有其他帧和已停读、实际保活/慢写/关停码，防已取消排队作业拖住 tracker/关停，查同步编码拖健康连接，按 PY/真实不变量裁决及验证。勿随意改原有协议，关停码若是旧迁移策略与资源控制无关按 mission 明确保留并说明。共享池混合验证另由接线负责。架构 S6 与正确 S4 关于 WS 依赖的无法在域内处置项列证据交接。
