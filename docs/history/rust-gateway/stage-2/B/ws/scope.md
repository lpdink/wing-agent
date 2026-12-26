> 来源 `T/B/ws/scope.md`，原件第 1–1 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

步骤 B-ws，树 W/rp-B-ws，D=T/B/ws，审查树 rp-B-ws-review。独占 crates/wing-gateway/src/platform/ws/、boundary/event.rs、boundary/tools.rs。覆盖 WS 256 连接、订阅数、fences、收发字节、槽、全局预算与展开、不同编码解码器、writer 机械限额、队列、超时、真实 WS 依赖与默认、控制/工具/普通通路及错误传递。严格对照 PY gateway/server.py、frames.py，保留真实 8/16 MiB 和每连接待发事件 128 MiB 的对象、字节计费、持有期和满载动作。不可变成消息条数、全局配额或误拒大事件。保留单连接顺序、原子绑定/重订、ACK、慢读端处理、取消清理和真实 OS 失败，不跨连接串行。真实 WS 跨旧阈值、慢读并行、大帧重组、断开、重订、ACK、边界计费等可控验证。HTTP 外层由另一人处理，标明残留和合流验证需求。
