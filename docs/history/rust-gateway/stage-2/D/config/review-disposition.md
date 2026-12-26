> 来源 `T/D/config/review-disposition.md`，原件第 1–21 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# 独立审查处置

Reviewer `〔会话标识〕`，审查 `5f5775e00e6f3407e814e182df77fb43646a68fd`。报告原件 `review.md`。`review-wait.json` 和默认 done 信封同一条已结束审查，台账只登记一次。

| 项 | 处置 | 证据或阻塞 |
|---|---|---|
| B1 | 改成每隧道低层 HTTP/1 连接池。拨号、请求上传、响应体和销毁共同持有连接资格。传完仍可复用的连接才回池。退役封池，等待者取消可释放。锁定 HTTPcore 1.0.9的 `_assign_requests_to_connections` 用 `_connections` 总长度判断 20 的闲置淘汰时机，按该执行语义实现。5 秒失效只在池操作时清理 | 补充探针 99 条保持，带未完上传和早响应的第 100 条仍占真实 socket，额外请求待至上传完成才进。先验证同对象复用，空闲 6 秒不关闭，再验证下一次 checkout 替换。原探针继续覆盖活跃取消、队列推进及真实进程退役 |
| B2 | 低层发送 `Uri` 原路径，目标地址由拨号独立持有 | PY、返修真实 `CONNECT /a%2Fb?q=%2f HTTP/1.1` 内容逐字到达上游，上游 405 返回。成功 CONNECT 仍走原有意外升级的协议判断 |
| B3 | 去除 Hyper 默认 100 项拦截，由读边界识别 HTTPcore 100 KiB 未完成事件。WS 使用 Python 默认 128 项、8192 字节行和拒绝体 1 MiB。协议栈的 HeaderMap 表示以及 HTTP chunk trailer 和极端分段仍有已知剩余 | 110 项合法短头 200 并透传最后一项。105 KiB 未结束头按 Python 返回 502。现有层仍最多容纳 32768 个 HeaderMap 条目。websockets 依赖的环境覆盖值和非默认 trailer 表示需要另核 |
| B4 | 本地写向上游失败时继续上游读泵转发数据和关闭，隧道取消与网关关停仍能中断 | 真 WS 暂停读，读取完整 12 MiB、`buffered-tail`、4001 和 `upstream finished`，与 PY 一致 |
| B5 | 客户端消息长度错误映射 1009，对远端做正常关闭 | 真 WS 和本地双向管道跨两段 8 MiB 加 1 字节，客户端实收 1009。另有上游 16 MiB+4 不截断的实证 |
| B6 | 保持阻塞。当前锁定的 serde_yaml_ng 无可配置深度/重复边界，当前 Cargo 未启 serde_json 的深树接口，且只换这两个限额无法解决所有权树展开复制和安全写回 | 真设置请求 135 层 JSON 仍是大小无关的 `ok:false`，六级非循环共享 YAML alias 热重载仍失败。PY 两项通过，Reviewer 另实测 135 层 YAML 通过。依赖接线需栈安全深树与 YAML 共享表示，不能再加一层临时阈值 |
| S1 | Refresh 在开始扫描时从已发布 ConfigService 快照取配置，Configure 继续使用显式载荷。队列仍串行 retire 和 probe | 当前线程屏障，配置先发布而 Configure 尚无命令，Refresh 显式见新别名 |
| S2 | Actor 检查即将执行的 Refresh 回执是否已关闭。已开始的扫描和共享探测照常结算 | 队列 Future 先显式 pending 再取消，放行 actor 后无额外快照读取 |
| S3 | 移除声明路径、模型诊断和密文告警位置的字符裁剪，完整路径用于去重 | 相同 600 字符长前缀的两个 Fleet 声明各保留独立结构化诊断。既有密钥掩码和 Python 确有的诊断摘要上限保留 |
| S4 | 遍历任务改堆上迭代，字面前缀单次推进。保留递归 glob、祖先软链环及最终排序 | 30000 个字面路径组件到达 OS，已有 65 层真实路径和软链环不变 |
| N | 修正事务守卫注释。追加真实 TCP 设置写入断开测试与 68 个 owner 反序 drain | 在已落盘且 Provider 发布仍受屏障时断开，下一次保存真实 409，已提交版本仅发一次设置事件，备份为原文件 |

本轮整体 Rust 90% 覆盖率未测，本地没有 `cargo llvm-cov`。生产 ingress 合并后 516 并发仍需 B 和集成树复验。配置域的独立真实 TCP Fleet 路由已跨 512。

最终验证为 93 项配置域回归全通过以及 `final-probe.log`、`review-final.log`、`review-final-py.log` 真网关探针全通过。最新尾帧探针先确认代理已写出大消息帧头，再关闭假上游套接字，以区别中转尚未收到的数据和已经进入代理的数据。`files-{r0,py,r1}.log` 另覆盖 64 MiB 文件，R0 在 setup，PY/R1 现读、备份原字节和重载完成。
