> 来源 `T/A/formal/fix-control/decisions.md`，原件第 1–21 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A2 组审退修决策

正式 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。唯一行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。沿正式 A2 的独占树、实编 ELF 和冻结原件。Go 与本轮行为裁决无关。S4、S6、N2 为本轮归属，其它审查条目及原总门禁状态按原报告保留。

## Arch S4

| 执行链与作用域 | PY 依据 | R0 满载 | R1 处理和本轮证据 | 待决 |
| --- | --- | --- | --- | --- |
| HTTP gzip `platform/gzip.rs:25–71,102–131,222–245`。单位为单块实际压缩工件，单事件循环的独立 40。permit 从入 worker 到实际工作返回，未跨入 socket 排空 | `gateway/app.py:158` 挂载最低 1 KiB 的 gzip。锁定 Starlette 1.10.0 `middleware/gzip.py:30–42,212–217` 为每事件循环的独立 `CapacityLimiter(40)`，单块达 128 KiB 才用；AnyIO 4.16.0，identity 直通，小块 inline | `platform/gzip.rs:23–59,112–147` 的 16 admission/8 execution。旧 admission 满时可走 identity fallback 或 gzip stream fallback，因此只看 HTTP 200 无法判定大块工件已进入 | 两端在四条真实 identity 零窗口响应和 16 个 gzip permit 持有期间，第 17 个真实大块先完成。之后实占 40 个，第 41 个待释放才进 worker。同闸下完整 identity、小块 gzip、列表与冷回均先完成。先 RST 一个 active，再释放该 worker，后继进入并完成，另外 39 个保持。最终 41 个大块完整解压、另 1 个 RST；3 个慢读兄弟完整排空。保留 40、协商及生命周期，旧 16/8 已由本次执行反证。 | PY 观测到 AnyIO 等待队列 `40 40 1`。R1 实测 permit 的工作线程入口、TCP 无响应和只放一项后的第 41 条入场，内部 `acquire_owned` future 未单独捕获，不能从未读到响应归因精确停在哪条指令。本轮只证明单帧真实会话历史路由，不能外推全部流式块。 |
| 共享默认 executor `platform/default_executor.rs:23–55,63–128`。单位为源自 PY 默认 `asyncio.to_thread` 的物理工件，含取消后尚在执行的工作 | 锁定 CPython 3.12.13 的 `asyncio/base_events.py` lazy default executor 与 `concurrent/futures/thread.py:146`。本机 online CPU 16，公式 `min(32, cpu_count+4)` 得 20，现场 Python 实际 executor 20。其与 Starlette gzip 独立；亦须区别 AnyIO 自己的默认 40 | gzip admission 双门与这条 PY executor 调用规则无等价关系。R0 其它资源门沿原表归属 | 对应调用链分别为文件上传 `tools/host/routes.rs:745–775` ↔ PY `gateway/routes/session.py:451`，list `session/http/list.rs:160,201` ↔ PY 同文件 `:587` 和 `gateway/session_list.py:109`，usage `services/ops/routes.rs:204` 及 `rollup.rs:134` ↔ PY `gateway/routes/usage.py:66` / `runtime.py:581`，维护 `services/ops/maintenance.rs:124,141,182,299` ↔ PY `runtime.py:559,567`、`background/spill_retention.py:233`、`session/manager.py:1386`。R1 两阶段补证实查这些资源作用域的边界。 | 本次实占共享工件用上传临时文件的 `fsync`，无独立饱和 usage、list、定时维护三条链。挂闸是验证场景，非自然持续工作或性能结论。 |
| 冷恢复 `session/http/routes.rs:45` → `session/owner/mod.rs:496–575` 的独立路径与 per-SID 安装锁 | PY `gateway/routes/session.py:140–165` + `session/manager.py:599–674` 是同步恢复和安装。唯一可写实例、generation、归档写保护是正确性前提。 | R0 全局 4 历史冷开容量拒绝已由首轮四卡第五原件证明 | R1 20 条独立上传实际在 `fsync` 内持闸时，真实大块 gzip 与已 release 的独立 SID 先 `/resume` 并读回历史。然后仅放一个上传，第 21 个实际进入 `fsync` 并完成，仍持 19 个，最终 21/21 bytes 落盘。未走共享默认 executor 的冷回边界有真实对照。 | PY 同上传试验首个 `fsync` 命中，第二个未到闸即超过原探针 15 秒 observe deadline。`store/file.py:550–554,836–887,1173–1176` 有同 FileStore 写锁，解释这一更早串行点。清理放闸后两个文件均有字节，未取得两条 HTTP 成功收据。PY 这份失败是本夹具无法以该路径占满 20，不能标成默认 executor 20 已对照打满，也不能用来取消写/归档同步。 |

普通包和 LLVM lib 原件中，`gzip_waiters_keep_negotiation_and_stream_encoding`、`first_gzip_job_failure_returns_500_and_a_later_failure_ends_the_body`、`cancelled_request_keeps_its_permit_until_running_compression_returns`、`tcp_gzip_awaits_its_first_frame_and_progresses_with_shared_pool_occupied` 及两个 `default_executor` 测试各自为 `ok`。TCP 测试所占是 Tokio `spawn_blocking` 池，和产品 `default_executor` 是不同证据。LLVM lib 仍 101，压缩候选持久化 B1 原红与 HTTP gzip 两者作用域不同；本轮没有重跑门禁或替代其退出。A3 原 16,000 字节 Fleet 三态照旧只证明自身业务判据。

## Arch S6 受控部分

原 `F/control/observer/run.sh` 仍绑定原输出。新增无覆盖入口 `facility/replay-frozen.sh`，明确给新目录、原 `observe.py`、原冻结 `run.sh` 和原参数。使用同一 R1 正式树实跑独立 `--case aside-cancel`，旁路监听/映像证据和原设施结果均 0。原目录上再执行新入口时在 `mkdir` 退出 1，所有新首跑文件摘要复核 0，未重新启动网关。正式 `F/control` 的 292 项清单复核 0。本项只处理 A2 入口，A1 锁配对任务另归 A1。

## Arch N2

正式 A2 仍是 33/34 个活体 `/proc/exe` 摘要与监听 FD 联合记录。正式 `large-wake` 快速重启继续标为间接，PID namespace 〔本地编号〕、监听 `〔IP 地址〕:〔端口〕`、健康及 `GET /api/wake/list?all=true` 成功，不能补写旧 host PID↔监听↔活体映像的联合证据。本轮新补证在隔离 R1 初启、重启健康回执后、下一操作前同步读取自己的 `/proc`，均直接取得 namespace PID、监听 inode/FD、映像设备/inode、完整 SHA 和隔离身份。PY 补证同样直接获锁定解释器两次映像及网关入口路径。新现场只证明新启动，原 33/34 保持。无需因缺快照重复原十项或二十节点。
