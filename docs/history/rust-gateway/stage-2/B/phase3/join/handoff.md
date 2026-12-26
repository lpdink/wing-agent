> 来源 `T/B/phase3/join/handoff.md`，原件第 1–34 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B 第三阶段接线交付

产品 `bdff78c9271d00ce4ab7fd4c47e0077d7cac7f7f`，合流起点 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。原已落盘 `c95fafa9a5df41ed30cee5bfcfbea242ad2ac286` 和 `64c095daf2c6190666b24067e6b7fef1c2ab9cc4` 均保留。恢复后 `63a87cef37d1e00567e147480dc6601ec67f84e0` 负责 writer 收口及长连接测试接口修编译，后续测试提交更新两条旧 EOF 测试以核对完整首帧和 1013，并修复测试表达式的多余借用。设施 `acf7681852c75a1ca519ade8cb0a1e689a375e4f`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。未改 Cargo、D、C Agent/工具、第三方传输、客户端或公开线形。未派人、未复审。[逐项决策](decisions.md)

## 接口与时序

`SocketSubscription` 只用于 owner 和 HTTP/WS 注册表的内部移交。`Hub` 按当前白名单对每次发布和物理连接选择一次。暂存副本共享同一次选择的 claim，连续相同内容且相同 RID 仍是两次独立发布。已选旧代随源 sender 退役排空，前缀保留精确连接和代次。`PublicationTurn` 在源选择点分配顺序，编码可独立推进，入同一 writer 必须按次序。已编码且在等待顺序的帧立即按字节持费，直至真实写完或弃置。普通 EOF 不关闭整个 socket，真实流异常仍有错误和连接处置。旧测试中过期代和取消的断言保留。

发生 backlog 回收时立即停止新准入和取消未启动的发送。已开始的普通帧可在现有 5 秒回收窗口内收口，同一窗口剩余时间用于 `1013 slow consumer`。若已到真实写超时、IO 失败、整个回收窗口耗尽，或工具送出被取消后存在半帧，仍封写，不以 Close flush 陈旧数据。超大初始前缀先完成真实 JSON 序列化。确定已大于现有连接字节边界时不构造额外分片，真实序列化错误与原 HTTP 收口形状保留。

## 验证

- A2-07/08 原 A release 工件 SHA-256 `216995d94cd3b527bacb0b01c5ab62b5bf17c93d5d679eb6ddb498723ea40330`，原样节点重现 `rcvd=None`。修复版原 `test_frame_chunking.py` 三项各三轮通过，逐轮独立保留输出，慢端 1013、回收和同名重连由原断言验证。附加审计逐轮核对两个健康端唯一 ACK、物理用户行、各 120 个顺序片段、完整助手文本和唯一终态、seed 释放。 负控（`resume/frames-baseline/run.log`） · 轮次 1（`resume/frames-delivered-1/run.log`） · 轮次 2（`resume/frames-delivered-2/run.log`） · 轮次 3（`resume/frames-delivered-3/run.log`） · 独立历史审计（`resume/delivered-frames-audit.log`）
- 同连接跨 SID：实际早事件投影门控期间，独立 socket 完成后发 SID。起点先后颠倒，最终同 socket 保持早后顺序。同一 RID 两条相同正文均保留。重订起点重复和旧独有丢失分别重现，最终旧独有在前缀前、新独有在后。真实 65 条成功 Glob 物理记录在绑定前确认，66 个原发布在绑定门内从正常 owner 路径释放，回放精确 65 条，后批完整收到一次。冻结夹具只门控或推迟原事件。 基线跨 SID（`logs/base-cross-identical.log`） · 最终跨 SID（`resume/cross-sid.log`） · 交集（`resume/overlap.log`） · 旧独有（`resume/old-only.log`） · 实际重订取消（`resume/rebind-cancel.log`） · 65 工具（`resume/confirmed-tool-cut.log`）
- 锁定 PY 与 Rust 真 owner/真 TCP 均复验 50,001 个分支、68 MiB 及更大冷历史，逐内容重组，核相邻出站帧、refresh 及同 SID 后继。C 原件 88,081,389 字节另作原字节复验。R0 对这几项返回 503。17 MiB `send` 单个真实用户行精确落盘且 SHA 相符。A 四条零窗口时第五个、同 SID 两条时第三个、四条冷开卡住时独立第五个、129 具名/257 匿名挑战均过。 R0 负控（`logs/r0-history.log`） · PY（`logs/large-perf-python.log`） · 最终大历史（`resume/large-resume-release.log`） · C 原字节（`resume/c-original-history.log`） · A 控制（`resume/a-final/summary.json`）
- 529 在途响应时 send、Ask、取消、18 行历史、全部 529 尾部和冷回放通过。接线起点已切断 C 的 Aside HTTP 与慢写回执依赖。最终慢 writer 仍阻塞时，HTTP 200 与健康端终态一致，同名确切实例替换成功。两组 512 门控和真实原生 EAGAIN 复验通过，跟踪实际未开始与已运行作业、HTTP 关闭后仍持有实例锁、正常释放和 errno。 529（`resume/mixed-529.log`） · B 256+256（`resume/wire-native.log`） · Tokio 512（`resume/wire-shared.log`） · 关停（`resume/wire-shutdown.log`） · 真实 errno（`resume/fault-all.log`）

## 热路径成本

同一 release 负控和修复窗口各读同等真实冷历史并完整消费帧。68 MiB GET+首批均 3 个 wire 线程，refresh 均 6 个。CPU 毫秒分别 140→120、90→90，墙时约 448.5→439.1、205.7→193.1。较大转义样本也为 3 和 6 个，CPU 280→280、230→210，墙时约 620.0→597.7、454.8→424.4。单机样本受其他验证负载影响，用于记录大消息实际分片和线程开销，不从单次样本推定提速。16 会话 96 轮同形负载的两个 2400 帧单订阅档分别为 576→578 与 576→576 个活跃 wire 线程，吞吐分别 1546→1555 和 1547→1559 帧/秒。双订阅同连接多 SID 档 4800/4800 帧，1057→1619 个活跃线程，CPU 560→610 毫秒，吞吐 3117→3021 帧/秒，p95 279.3→300.6 毫秒。等待连接顺序会释放空闲编解码线程，双订阅的额外创建开销在此负载已观察到。 多会话原始数据（`resume/flow-phase2-shape.log`） 起点 release（`resume/large-early-release-base.log`） · 最终生产等效 release（`resume/large-resume-release.log`） · 历史性能原件（`../../phase2/join/logs/isolated-performance.log`）

## 未决

**原始发布到实际编码仍存在前置计费缺口，阻断全域资源边界验收。** 投影首事件门控期间，同一物理连接已选 33 条真实 4 MiB text，合计至少 132 MiB，B 计费仍为 0，健康端独立。开门后实际已编码帧进入逐连接 128 MiB 计费并回收。当前已编码等待、在途以及开始帧收口均保费。前置缺口须与同步 `EventSink::publish` 的实际调用方接线，保留 owner 确认和已接受发布顺序，最终在生产者交付已编码帧或可等待其真实 admission 时收口。直接堵住同步调用或使用估算拒绝会分别影响共享执行资源或合法输入，未采用。 132 MiB 受控证据（`resume/raw-pressure.log`）

严格 Clippy 的 D `TokenCount::storage_bytes` 位于授权范围外。全包起点的 Aside 配置旧断言、compaction retry discard 等待已有确切同错对照。全包中两项实际 Grep 工具断言也在精确起点的稳定工件复现。普通盘和 `main` 静态范围见下。其他域按当前上游归属。 起点应用/Agent（`logs/package-controls.exit`） · 起点/交付 Grep（`resume/ripgrep-controls.exit`）控制门的超时及早期夹具编译、原慢端断言、工具观察未命中均保留原日志。

## 构建、全包与复现

- 最终锁定 release 与通过三轮原场景的 release 逐字节相同，SHA-256 `1df739c08b482555320238c05a812f2b64028cfbb8e7f2e07a4440bb8ce95572`。末次产品改动仅为测试参数去掉多余借用。 工件一致性（`resume/identical-production.sha256`）
- 最终普通库和插桩库均 **1152 通过、6 失败、5 默认忽略**，入口 4/4，doc 退出 0。Aside 规则配置旧断言、compaction retry discard、Grep 实盘 modes/ignores、Grep/Todo coercions 四项在 `561420da` 独立稳定工件复现。最后普通和插桩同时运行时另有两项超时，1025 条长序列在 1024 条已完成核对后耗尽整个 90 秒，C 归档轮换到原测试时限。末次测试表达式修改前，普通与插桩串行的两次整包各 1154 通过，1024/1025 和归档轮换均过。保留全部执行结果、门槛及退出码。五项显式重样本在同生产源码的测试工件中 5/5。 最终普通整包（`logs/delivery-lib.log`） · 最终插桩整包（`logs/delivery-coverage-tests.log`） · 串行普通包（`logs/handoff-lib.log`） · 串行插桩包（`logs/handoff-coverage-tests.log`） · 重样本（`resume/handoff-ignored.log`） · 入口（`logs/delivery-bin.log`）
- 最终 B 库生产行 **7000/7724（90.63%）**，独立 main **54/55（98.18%）**。fmt、注释预算和 R0 到交付的差异检查通过。严格 Clippy 唯一诊断为 D `provider/token_count.rs::storage_bytes` 未使用，实际退出 101。 库覆盖（`logs/delivery-coverage.log`） · 入口覆盖（`resume/delivery-main-coverage.log`） · 严格 Clippy（`resume/delivery-clippy.log`） · 最终 release 身份（`logs/delivery-release-sha.txt`）

设施入口见 [README](facility-notes.md)。Cargo 使用两个 jobs，网络和 PID namespace、独立 HOME/WING_HOME/会话目录及随机端口，清编排身份和五组 Linux capability。锁定构建与整包、覆盖、静态命令和各日志均在本目录。 隔离 capabilities（`resume/capabilities.log`）
