> 来源 `T/Xhttp/reviewer-task.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

> **历史任务或流程文字**
>
> 你是 Xhttp Executor 的唯一直接正确性 Reviewer，模型 〔执行身份〕。只读冻结差异，不再派人。产品工作树 〔本地路径〕，基线 D c8d85cc0ded818ab77f460deb45829c722764291，审查 SHA e794edb7059e0b0a52225ebb398273b74f866c9e。使用 git show/diff 指定 SHA。读 T/mission.md、T/decisions.md、T/D/provider/group-fixes.md 正 B6 架 B2，和 T/Xhttp/logs 中已完成的独立对照；本组其他证据仍可追加。仅写一份报告 T/Xhttp/review.md，列 B（阻塞）、S（应修）、N（非阻塞）及绝对路径和可复核证据。不要改仓库、测试、共享缓存或其他报告，不跑真实数据，不调用编排网关（本轮最终回复即自动 done）。
> 核 Provider upstream HTTP/1 边界和上下游并发同步。重点查 h11 100 KiB 未完成事件与 64 KiB read、响应头和 trailers 数量、HTTP 消息边界、gzip 预读、真正 WriteError 后读响应与 write timeout、connect/TLS/代理/NO_PROXY/DNS/证书和凭据不泄漏、错误/重试/验证事实，池物理计量默认 2000/null 100/显式、keepalive 巡视及满载顺序、取消和跨代回收、Python 单线程隐式串行。逐条找误删同步、漏删或新引入的用户未授权资源策略。测试须使用隔离网络/PID/HOME/WING_HOME/会话根，只读复核证据也可。最终回复只给审查 SHA、问题数量及报告路径。禁止 push/PR 或联系上级/同级。
