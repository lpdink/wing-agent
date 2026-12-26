> 来源 `T/B/session/rework-scope.md`，原件第 1–1 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

本轮独占 session/http/ 但排除 tests/resources.rs 第 678 行的关停码断言（由 WS 归属，最好将补测放单独文件），另独占 platform/ws/wire.rs、共享入口校验若必要的 boundary/mod.rs 和新建对应最小模块及 lib.rs。负责架构 B1/B2、正确 B5，覆盖 HTTP 和 WS 两边 JSON，先实测真 PY 完整端点边界再修，结构深度必须有可核验依据，不能用猜测栈深当产品配额，另核 UTF-16 等合法输入及错误优先序，未知字段、副作用和 4300 两侧。列表 DEL 按相同实际字节期望验真实 8 MiB/多1、拆分 reset 和后继。必要的 WS 回归写在 wire.rs 或独立测试文件经其引入，不改 ws/tests.rs。若改 wire.rs 保持 WS 调用接口，其他人并行负责连接调度和关停。
