> 来源 `T/D/verify/verification/README.md`，原件第 1–79 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D 组独立验收设施

所有入口从产品树执行。`VERIFY_LOGS` 和 `VERIFY_RUNTIME` 指向独占目录，路径使用绝对值。构建使用 Cargo jobs 2，测试和公开探针使用私有网络、PID、HOME、WING_HOME 及会话目录。探针只链接本地假 Provider、远程工具宿主和 SSH 桩。`prepare` 按提交归档六域脚本并安装锁定的 Python 依赖。

```text
V=T/D/verify/verification
export VERIFY_TASK_ROOT=T
mkdir -p "$(dirname "$V")/runtime-replay" "$(dirname "$V")/logs-replay"
export VERIFY_RUNTIME="$(dirname "$V")/runtime-replay" VERIFY_LOGS="$(dirname "$V")/logs-replay"
"$V/prepare"
"$V/checks" d
"$V/coverage" d-coverage terminal:primary terminal:review terminal:transport \
  config:probe config:files_probe config:review_probe wake:fanout144 wake:controls wake:disjoint \
  provider:bytes background:gateway_background background:gateway_http background:gateway_setup \
  background:gateway_ws tools:remote_global_burst tools:read-image
"$V/r0"
```

`checks`、`coverage` 和 `entry-isolation` 分别记录检查、harness 和 probe 的退出码。失败后继续收集独立证据，合并状态仍失败。`coverage <label> report` 专用于从已有原始 profile 复算行覆盖率。并行全量出现设置测试挂起时，可用 `VERIFY_ISOLATE_SETTINGS_HANG=1` 单独运行原测试并复算其他测试。插桩同样分离运行这条设置测试，并汇总两组 profile。`coverage` 校验生产与测试 ELF 的覆盖段，分别收集正常网关与测试 harness 数据。分母取正常 ELF 映射的 D 四个源码目录中的生产行，分子是合并数据中同一文件同一生产行的正计数。使用正常 rlib 覆盖对象与正常 ELF 的并集复算过分母。注释、测试模块和非 Linux 实现未借来提高分数。

`merge-candidates` 在原始 D SHA 运行，创建本地分支 `verify/rp-D-overlays` 并实际逐一 merge。失败后自动 abort。`entry-isolation` 在叠加分支运行，从 B 合并提交拷贝独享本地仓，依次叠加 C-storage、C-agent、C-entry，运行独立 owner 测试与关键探针。该分支用于核对与 C-history 冲突的 C-entry 接口。

```text
"$V/merge-candidates"
"$V/checks" overlay
binary="$PWD/target/debug/wing-gateway"
"$V/cases" overlay-wake r1 "$binary" wake:fanout144 wake:controls wake:concentrated \
  wake:disjoint wake:large_done wake:fanout wake:bad_row
"$V/cases" overlay-tools r1 "$binary" tools:remote_global_burst tools:batch17 \
  tools:same_target_order tools:same_target_mixed tools:same_target_todos tools:independent_mutations \
  tools:read-image tools:remote_disconnect tools:upload_staging_cleanup
"$V/cases" overlay-provider r1 "$binary" provider:bytes provider:body17 provider:default \
  provider:admission provider:null provider:one provider:lifecycle provider:anthropic-eof \
  provider:response-headers provider:wide-connection-limit
"$V/cases" overlay-config r1 "$binary" config:fleet516 config:probe config:files_probe config:review_probe
"$V/cases" overlay-background r1 "$binary" background:gateway_background background:gateway_http \
  background:gateway_setup background:gateway_ws
"$V/cases" locked-python py "$V/python-gateway" wake:concentrated config:fleet516 tools:batch17 \
  tools:read-image provider:default provider:response-headers provider:wide-connection-limit
"$V/entry-isolation"
```

已归档测试给出的 `r1` `remote_global_burst` 允许将 WebSocket 输入队列拒绝记作已结算。额外强断言要求 297 项全部成功、持久化和零容量错误。Todo 仍用上游冻结用例检查 64 项中的全部 32 个状态转换。ReadImage 用真实不同 PNG、WS 工具回执参数、内容 ID、落盘工具记录和 HTTP 逐字节读回交叉核对，另验缺失路径的真实文件错误。Provider 原探针发送 65 MiB SSE 注释和单独的 5 MiB 业务事件。`provider:body17` 再以 68 个已编号增量发送 17 MiB 业务正文，并核对完整回执和历史。响应头和整数两个探针成功退出表示差异已复现。

以下是六域冻结脚本的补充复跑索引。它们保留原入口和负载，命令末尾的 `label` 与验收主矩阵分开记录。首次使用应保持独立材料目录，必要时从独立 Python 基线按各冻结设施的版本要求准备独立依赖。

| 域 | 补充回归入口 | 本轮范围 |
| --- | --- | --- |
| Wake | `wake:payloads`，归档脚本 `runtime/wake/verification/run-stock.sh` 依赖工作树的 `wing`、Python 环境及原有 pytest 探针 | 主叠加重验七个核心公开用例；原 30 stock 用例的独立交付证据见 `D/wake/handoff.md`。 |
| Tools | `tools:http_capacity tools:registration tools:remote_per_host tools:remote_global tools:bash_concurrency tools:workspace_and_media tools:bash_slow_spill tools:files_and_search tools:grep_integer_limits tools:whitelist_regex` | 主叠加优先跑突发、排序、断连、暂存和 ReadImage。权限模式编译实验和非首要用例见 `D/tools/handoff.md`。 |
| Terminal | `terminal:primary terminal:review terminal:transport` | D 原树用插桩网关跑原 6+4+4，叠加回放可复用同一三组。 |
| Config | `config:probe config:files_probe config:review_probe config:fleet516` | 已在主叠加复验。 |
| Provider | `provider:bytes provider:body17 provider:default provider:admission provider:null provider:one provider:lifecycle provider:anthropic-eof provider:response-headers provider:wide-connection-limit` | 已在主叠加复验；最后两项为差异重放。 |
| Background | `background:gateway_background background:gateway_http background:gateway_setup background:gateway_ws` | 已在主叠加复验。断开中的 Usage SQLite 读、审计 witness 及真实 BUSY 也有产品组件测试。 |

## 最终候选终验

在原验证树用 `git switch -c verify/rp-D-final-candidate c8d85cc0ded818ab77f460deb45829c722764291` 建本地候选分支。将 `VERIFY_RUNTIME` 和 `VERIFY_LOGS` 设为新目录，`VERIFY_TASK_ROOT` 仍指任务根。先完成候选标准门禁和插桩首算。插桩助手会复制 ELF，后续切树时可继续在独立 ELF 上完成真实网络覆盖。

```text
"$V/prepare" final
"$V/checks" final-d
"$V/coverage" final-d-coverage terminal:primary terminal:review terminal:transport \
  config:probe config:files_probe config:review_probe wake:controls wake:disjoint provider:bytes \
  background:gateway_background background:gateway_http background:gateway_setup background:gateway_ws \
  tools:remote_global_burst tools:read-image
"$V/final-merge"
"$V/checks" final-integrated
cp target/debug/wing-gateway "$VERIFY_RUNTIME/integrated-standard"
binary="$VERIFY_RUNTIME/integrated-standard"
for domain in wake wake-stock tools provider fleet fleet-ws terminal background memory; do
  "$V/final-cases" "integrated-$domain" integrated "$binary" "$domain"
done
"$V/coverage" final-integrated-coverage wake:controls wake:fanout144 tools:remote_global_burst \
  tools:read-image tools:same_target_todos provider:body17 config:fleet516 \
  background:gateway_background background:gateway_ws
```

`final-merge` 真合精确 B 与 C-join 提交，每个第二父节点均校验。用 `final-cases ... candidate ... terminal` 对照旧平台宽限，`integrated` 透过原终端夹具和同一 5.5 秒屏障改验无旧诊断且退出 0。`provider` 保留原 65 MiB SSE、2001/4097 池用例，另重启同一 HOME/WING_HOME/session 目录并公开 resume 后逐字节读取 17 MiB。单图联动用 69 字节 PNG 验证 null、68、69、`2^63` 和 `u64::MAX`。响应头与值域探针的预期差异退出 0 表示差异复现。`memory` 用独立 SQLite 连接取得真实 WAL 写锁，在实际 `memory.db` writer 的锁等待中用管道屏障挂起。66 个请求头发送完成后核对旧快照可读，释放后核对所有回执和新值。所有二进制、首轮失败和补验可以分别按各日志的命令行与哈希追溯。
