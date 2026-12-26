> 来源 `T/D/config/review.md`，原件第 1–44 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/config 独立正确性审查

**需返修。** 审查范围 `a97bd697550c1f79ef5fb9ee933c834252755772..5f5775e00e6f3407e814e182df77fb43646a68fd`，唯一行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。以下 Rust 路径相对 `crates/wing-gateway/src/`，PY 路径相对 `libs/core/wing/`。隐式依赖边界也按 PY 对照裁决。

## [B] 阻塞

1. **Fleet HTTP 满池按交换许可计数，实际连接可以达到 101，空闲回收的触发时机也变了。** `config/fleet/http.rs:24–41,267–295,316–341` 在每个 `Target` 放一个许可池，收到无响应体的响应头就归还许可。独立真 TCP 复现中，99 个 GET 在上游等待，第 100 个 POST 声明 4096 字节只发送 1 字节，上游先发 `200 Content-Length: 0` 并等待剩余上传。R1 第 101 个请求进入业务，观测到 101 个仍存活的上游套接字。PY 同期第 101 个继续等待，上游为 100。另一次独立探针中，空闲 7 秒无后续访问时 R1 已主动关闭连接，PY 仍保持，之后的第一次访问双方都改用新连接。锁定 HTTPcore `_async/connection_pool.py:218–255,270–338,389–420` 按连接对象借还，清除过期和超额 idle 随新增或移除排队请求触发，`_async/http11.py:80–106,238–286` 通常先写完整请求体，完成协议周期后才标 idle。Hyper legacy `client.rs:348–363,403–446` 还可在 checkout 胜出后继续完成已经开始的另一条拨号。**最小改法**：在同一隧道的连接所有者处实现真实的每隧道 100 连接对象、同池 FIFO 等待、取消移除、20 idle 和 5 秒在池操作时淘汰语义。归还以协议周期或连接关闭为准，拨号计入对象，隧道退役时封口并关闭其池。保留独立 health 连接。用早响应、满池队首取消和退役三种交错验证。

2. **Fleet HTTP 改写 CONNECT 的上游请求目标。** `config/fleet/http.rs:225–237,265–274` 生成含原始 path/query 的 URI，但锁定 Hyper legacy `client.rs:312–319,913–927` 对 CONNECT 强制生成 authority-form。实测向两边发送 `CONNECT /m/host0/a%2Fb?q=%2f HTTP/1.1`，上游回显收到的首行并统一返回 405。PY 收到 `CONNECT /a%2Fb?q=%2f HTTP/1.1`，R1 收到 `CONNECT 〔IP 地址〕:<隧道端口> HTTP/1.1`。PY `gateway/fleet/routes.py:108–121,152–161,235–246,268–286` 对任意方法使用原始 origin-form。普通请求 `GET //a/../%2f?x=%2F&&k=+` 在双方实测逐字保留。**最小改法**：在 Fleet HTTP 传输层将拨号地址和线上请求目标分开，使用可按收到的字节发出 origin-form 的路径。用真上游固定 CONNECT 非 2xx 的目标和响应，独立核对成功 CONNECT 的现有协议行为。

3. **Fleet HTTP 和 WS 握手仍受 Rust 依赖中不同的报头边界限制。** `config/fleet/http.rs:29–39,154–156,201–214,307–311` 与 `config/fleet/ws.rs:234–244` 走 Hyper HTTP/1 默认解析。Hyper 1.13 `proto/h1/role.rs:31,1045–1055` 和 `proto/h1/io.rs:23` 默认 100 项、约 408 KiB 缓冲。真 HTTP 上游返回 110 个短 `X-Field-*` 加标准头，PY 返回 200 并透传 `X-Field-109`，R1 返回 502 并使同一隧道下线。锁定 HTTPcore `_async/http11.py:45–62` 的 h11 上限是 100 KiB 的未完成事件，含义与固定头项数不同。WS 上游 PY `gateway/fleet/routes.py:404–416` 使用锁定 websockets，其 `http11.py:45–49,380–444` 默认限制 128 头项和 8192 字节的行。现有 Rust WS 握手沿用 Hyper 的另一组边界，后者以源码核对，未独立实测。**最小改法**：在 Fleet 的 HTTP/probe 与 WS 握手入口采用能分别表达两套 PY 解析规则的解码路径，必要时与跨区依赖归属接线。用合法多短头、未完成长头和 WS 长行边界验证原错误语义，避免调大 Hyper 数值充当完成。

4. **WS 双向背压下，正常上游 close 可丢已到达的数据和关闭理由。** `config/fleet/ws.rs:289–309,354–385` 在本地→远端写失败时立即结束整个 `select!`，丢掉仍在发送的远端→本地 relay，再合成 1011。独立真 TCP 探针暂停客户端读取。上游依次发 12 MiB 二进制、`buffered-tail` 和 `4001 upstream finished`，上游退出后客户端再发送数据并恢复读。PY 收到 12 MiB、13 字节尾帧和 4001 原因，R1 收到 12 MiB 后直接收到 1011 `Upstream connection lost`。PY `gateway/fleet/routes.py:303–358` 正好区分这种写侧 `ConnectionClosed`，等接收侧先排空已有数据并转发关闭。`config/fleet/tests/ws.rs:91–127` 只验证无对端关闭时恢复发送，最后人为触发关停。**最小改法**：上游连接已关闭导致的本地→远端写失败只结束该泵，保留远端→本地泵直至按序发送已收到的数据和 Close。保留真实本地断连、关停及关闭握手的分支，用上述交错固定尾帧和关闭码。

5. **WS 客户端侧 16 MiB 限制仍缺少 PY 的关闭语义。** `config/fleet/ws.rs:65–70,205–216,301–309,386` 正确地只对从本地客户端读取的消息启用大小限制，但 `MessageTooLong` 落入通用 `End::Lost`，只向远端尝试正常关闭。独立真网关发送两段各 8 MiB 再加 1 字节的分片消息，PY 客户端明确收到 1009，R1 客户端未收到 Close 帧。PY 基线 `gateway/fleet/routes.py:303–312,345–352,405–416` 配合锁定 Uvicorn 配置的客户端入站 16 MiB 和 websockets 的消息过大关闭，上游 `max_size=None`。冻结探针复跑确认上游→本地的 16 MiB+4 消息在 PY/R1 都完整到达。**最小改法**：将本地接收的大小错误保留成专门的协议关闭原因，先在可写的本地连接上送出 1009，再按基线清理远端。覆盖分片聚合阈值、边界值与反方向大消息。

6. **有效设置仍被 JSON 深度和 YAML 深度、别名展开次数阈值拒绝。** `config/settings/save.rs:28–53` 用 `serde_json` 解嵌套文档并把深度错误归入不可写，`config/input.rs:228–255` 用 `serde_yaml_ng` 的 128 层、`events.len()*100` 次别名跳转限制，`config/settings/emit.rs:37–49` 回读也重用该限制。真网关实测 `providers[0].extra_body.custom_nested` 的 135 层数组在 PY 保存成功，在 R1 得到 HTTP 200、`ok:false` 和「设置无法无损写入 YAML」。135 层的顶层扩展和六级的非循环共享别名 DAG 分别热重载，PY 两份都接受，R1 两份都报配置非法。D-config-6 已披露此项。PY `config/loader.py:64–98`、`config/document.py:174–196` 使用 PyYAML，`runtime.py:1115–1149` 校验回写往返。**最小改法**：配置解码、投影及回写使用栈安全的深树处理，YAML 用可表示共享别名的解析与保留路径，确保有效树/DAG 可以读、存和热重载。保留真实语法错误、无法无损写入和现有备份规则。需要跨区处理依赖时保持该项为阻塞。

## [S] 应修

1. **Fleet 刷新和配置发布之间有跨代窗口。** `config/reload/mod.rs:787–813,881–905,1060–1073` 先让新快照/运行路由对其他 Tokio 线程可见，再将 Configure 入队。`config/fleet/mod.rs:157–160` 和 `config/fleet/supervisor.rs:102–109,208–231` 的 Refresh 只读 actor 上次收到的设置。例如发布移除某 alias 的 N+1 后暂停发布线程，另一线程的刷新先入队并按 N 扫描、探测，甚至可以先回 200。单队列只对已入队命令提供 FIFO。PY `system.py:102–113` 先加载新的单例，`gateway/server.py:513–515` 刷新用 `load_config().fleet`，`gateway/fleet/supervisor.py:132–167,212–220` 在互斥下重建并清理退役 worker。**最小改法**：让配置发布和 Fleet 刷新共享代次，刷新按已发布设置取值或等其对应代次进 actor。保留同代 FIFO、旧 worker retire/join 和目标身份检查。用发布到 Configure 入队间的屏障覆盖窗口。

2. **取消尚未开始的 Fleet 刷新仍会做扫描、改可见 hosts 并触发探测。** `config/fleet/supervisor.rs:141–160,208–231` 入队后始终执行，`reply.send` 是首次接触已取消结果。例如阻塞一次扫描，追加刷新后丢弃刷新 future，编辑 SSH config 后释放扫描，排队的已取消刷新仍能发布别名。此项是 future 取消的源码交错，未把 TCP 断开等同于 PY handler 取消。PY `gateway/fleet/supervisor.py:132–138,212–220` 中，被取消的锁等待者不会进入 discovery，已创建的共享探测通过 `shield` 继续供其他刷新使用。**最小改法**：actor 在开始 Refresh 前检查等待者是否仍存在，已经开始的 reconcile 正常结算，已提交的 Configure 和当前共享探测保持各自生命周期。

3. **结构化诊断仍截断长声明，截断后的路径还参与去重。** `config/catalog.rs:77–84,125–134,166–177` 对列表前缀 512 字符、字典键 128 字符做截断，再把路径交给 `Problems::seen`。例如两条 `fleet.hosts` 的键有相同的前 128 字符且同一个子字段出现同类 YAML 投影错误，投影路径相同，后一个条目被吞。`config/snapshot.rs:458–494,514–519` 的重复调用名、重复 ID 及 token 交叉校验消息也继续截断。PY `config/problems.py:269–288,396–414` 以完整名称和声明位置报告，`gateway/routes/settings.py:124–158` 投影全部问题，已知摘要上限在其他路径。**最小改法**：诊断路径和去重键使用完整声明位置，去掉这些消息的字符阈值，保留敏感字段脱敏、控制字符清理以及已证实的 PY 摘要上限。用两个相同长前缀的 alias 和长调用名固定可区分结果。

4. **资源扫描去掉 64 层后，字面路径仍把每个分量放在 Rust 线程栈上。** `config/resources.rs:605–641,647–661,693–740` 的纯字面路径直到全部递归完才第一次做文件系统调用，极长的输入可能先耗尽工作线程栈，连预期的 OS 路径错误都无法到达。命令、预览和正常资源加载均经此路径。这项是源码风险，未做进程栈耗尽测试。PY `context/resources.py:172–188,232–252` 和 `commands.py:174–185` 交由 `glob`，无通配符时 CPython 3.12 `glob.py::_iglob` 直接检查路径。**最小改法**：迭代处理字面分量及遍历帧，保留排序、匹配语义、真实错误处理和祖先软链环检测。用可达的深目录与 OS 判为过长的字面路径分别验证。

## [N] 细节及已核对的不变量

1. `config/reload/mod.rs:571–572` 的注释仍称 `activation permit`，现在持有配置事务 guard。改成事务结束于发布结算后即可。
2. 配置事务仍由同一 guard 覆盖现读基线、备份、原子替换、代次发布与设置事件。`config/reload/mod.rs:622–642` 等锁发生在创建 detached 作业之前，取消等待 future 无写入。通过准入后，`config/settings/mod.rs:54–85` 的磁盘提交和发布由 `TaskTracker` 持有至结算，HTTP waiter 消失不会撤销，发布失败会进入设置诊断。`config/mod.rs:390–401` 与 `config/reload/mod.rs:1116–1159` 使用同一状态读写边界封住后台准入并 drain，随后串行拆 owner。与 PY `runtime.py:1081–1168` 首个 await 前完成磁盘读写和随后的事件顺序一致。单测覆盖 route future 取消、外部替换、事件一次且先于后一提交，以及关停等待。未单独用真 TCP 连接断开与提交屏障重做该组交错。
3. `config/fleet/supervisor.rs:129–180,255–292,315–324,441–473,526–569` 保留准入与关停封口、单 `Host` 的目标对象身份、指针相同才撤销当前目标、取消并等待退役 worker 以及每次 SSH 重连新建 `Target`。PY `gateway/fleet/supervisor.py:144–167,196–210,222–274` 保护相同不变量。保留这些同步。冻结探针覆盖真实上游失联和进程回收，单测覆盖退役、更新和重新连接。持有扫描的 FIFO 与关闭后等待 scan 退出均获单测验证，跨代窗口见 S1。
4. 冻结探针确认 100 个普通 Fleet 交换持有时同隧道下一条等待、独立隧道继续，断开其中一条已启动交换后等待者进入。它未覆盖所有池内等待取消或上传未完时对象仍活跃的情况，后者见 B1。Rust 现有 516 条通过的是单独 Fleet Router，见 `config/fleet/tests.rs:410–491`，与生产 ingress 合并后的跨阈值实验仍待完成。

## 实证命令、结果及待决

- `git rev-parse HEAD` 为 `5f5775e00e6f3407e814e182df77fb43646a68fd`。`git diff --check a97bd697..5f5775e0`、`cargo fmt --all --check`、`python3 -B scripts/ci/comment_budget.py` 和审查树 `git status --short` 均通过，注释违规 0，工作树干净。实施者产物来源由 `product.sha`、实施树 HEAD 和 `r1-build.log` 核对。
- 用已构建测试产物在临时工作目录运行 `env -u WING_SESSION_ID -u WING_MODEL_NAME HOME=<临时目录>〔本地路径〕 WING_HOME=<临时目录>/wing WING_SESSIONS_PATH=<临时目录>/sessions <wing_gateway-37513b16cb6b54ea> config:: --test-threads=4`，87 通过、0 失败。`r1-build.status` 和 `r1-clippy.status` 为 0，Clippy 材料有 manifest 的 `image`、`tracing-appender`、`walkdir` 未用依赖警告。此轮重跑测试二进制，未独立重新编译或重跑 Clippy。
- 冻结验证库 HEAD `db3c871` 且工作树干净。在独立临时日志目录，用 `py-baseline/.venv/bin/python -B verify/probe.py <py|r0|r1> <对应网关> <临时网关日志>` 分别复跑，三个退出码均为 0。R0 实证第 101 个 HTTP、第 33/129 个 WS 和部分刷新 503，PY 与 R1 的冻结用例均通过。PY/R1 的 24 个刷新全 200。设置体积、预览、指纹、备份和真实上游断线符合冻结断言。
- 补充实验以 `py-baseline/.venv/bin/python -B -` 运行隔离进程，复用冻结 SSH 桩，临时 HOME、WING_HOME、会话目录、回环端口和工作目录，结束后检查 SSH PID 与 ControlPath 已清理。复现参数和线上的实际结果见 B1–B6。B1 的首次诊断运行在 PY 的下游收尾读取遇到 aiohttp 短响应，收窄到满池观测后两档干净退出，稳定结果为 R1 101 个存活套接字且第 101 个已进入，PY 100 个且第 101 个等待。
- 材料无覆盖率产物，未核实任务要求的整体 90%。待决为池/解析的跨区接口修正、合并后生产 ingress 的 516 条入口验证，以及 S1/S2 的屏障测试。现有证据未给任何额外容量策略提供授权。

**最终裁决为需返修。** 对 B1–B6 的实测分支置信度高，对 S1–S3 的源码交错为中高，S4 为源码风险。主要剩余风险是满池中实际连接超数、合法配置或报头被拒、有效 WS 数据和关闭原因丢失，以及设置发布后短时间内刷新仍基于旧代。
