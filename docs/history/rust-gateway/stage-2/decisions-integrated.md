> 来源 `T/decisions-integrated.md`，原件第 1–14 行。历史材料仅供参考。 · [总览](../README.md) · [来源清单](../SOURCES.md)

# 资源策略跨域裁决与机制原表

首个全域审查锚点为 `44562e4b166291e3ea8d2415332e04e8a989cde8`。分域表包含取证历史，后续同 ID 以时间较新且已合入的实测为准。相对证据链接从原表所在目录解析。交付总表开头的跨域裁决优先。

| 场景 | 已合入的行为和判据 | 分域证据和仍需披露的差异 |
|---|---|---|
| 并发入口、冷开和订阅 | HTTP 与 WS 不因 256、128、全域 4、同会话 2 等旧值提前失败。保留单会话顺序和 owner 唯一归属。读取消后仍由实际工作者收尾 | A/early/control、B/phase4/join、C/verify。配置加载、冷历史、入箱、投影和落盘各层分别取证 |
| 连接待发 | 8 MiB 软切片、16 MiB 单帧硬限、128 MiB 每物理连接待发字节按 Python 保留。不能分 SID 重置、按条数拒绝或按总历史预扣。独立工具、Aside、普通回合均覆盖 | B/phase4/join、C/verify。33×4 MiB 真实写入跨界，慢端 1013，健康端按持久 UUID 收齐；超大首回放 HTTP 可确认 |
| Agent 与工具 | 入场准备可并发，冲突文件与 Todo 转换保序。持久确认、重入和归档屏障保留；两独立文件同步重叠但 fsync 总数不减。远端直发及新工具精确数字已联通 | C/agent/phase5、C/join/phase3、C/verify。原盘 1025、64 Todo 和 140 层参数。每笔并行同步可多一个临时线程 |
| 共享执行资源 | Read 专属 4、workspace 40 和真实物理释放按 PY 对照。去掉额外 Tokio 池等待，保留有证据的共享工作和排序，未硬编码本机默认池宽度 | D/round4/verify、Xhttp/native-dns-56dfbc23。原生线程仍依赖 OS，三个 DNS 同发 Rust 3 对 PY 2，列表、Memory 等共享成员物理入场不完全相同 |
| Provider 与后台 | 连接池默认 2000，null 100，显式按配置。按池隔离，首地址立即拨号，保留后续错峰。Audit 单 writer 和见证、4096 有界队列按 PY。Wake 保留每目标语义和重复抑制 | D/round3、D/round4、Xhttp。登录、取消、真实上游失败不可降级。监听溢出与产品首尝试须单列 |
| 存储与深度 | 历史、pending 和元数据保护栈安全及原字节语义。保留真实坏记录处理，禁用自设 1000 层门槛 | Xdeep/join、Xdeep/repair-storage、C/agent/phase5。9988 层空对象标题冷暖差异、其他 aux、循环 YAML 边界仍单列 |
| HTTP 传输 | Fleet 按物理 TCP 读批与 Python 未完成事件分别判断，按需增长字段槽，同名值逐项追加。保留 100 KiB 未完成语义 | D/round5/config 覆盖 Xin2-04/05。普通入站 100 头、417792 字节缓冲、目标长度及 trailer/extension 仍受 Hyper，HeaderMap/Name 与 Uri 有表示限制。Xin/final-c512 已核对原版和公开依赖，需跨客户端共享类型或更换整条传输接线，列为未解决 |
