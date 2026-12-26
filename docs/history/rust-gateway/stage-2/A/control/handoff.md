> 来源 `T/A/control/handoff.md`，原件第 1–33 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# A2 验证交接

设施位于 `facility/` 独立 Git 仓库。适用环境和复跑命令在 `facility/README.md`。以 `facility-reviewed.sha` 指定的提交开展审查。最终 SHA 和审查处置见 `ledger.md`。

| 证据 | PY | R0 |
| --- | --- | --- |
| 受控主体 | `py-control-frozen/summary.json` | `r0-control-frozen/summary.json` |
| 归档交错的独立修正运行 | `py-archive-frozen/summary.json` | `r0-archive-frozen/summary.json` |
| 20 个冻结 PY 原版 probe | `py-probes-frozen/junit.xml` | `r0-probes-frozen/junit.xml` |
| Rust 构建及门禁 | 依赖安装在 `py-sync.log` | `r0-build.log`、`r0-rust-test.log`、`r0-fmt.log`、`r0-clippy.log` |

每个受控子目录保留 `wire.jsonl`、`provider-requests.json`、`runtime/gateway.log`、`runtime/sessions/` 及 `result.json`。同次运行的命令、二进制摘要、锁定 probe 树 SHA 和退出码在运行根。冷开 `open-gates/*.seen` 保留实际 TID 和绝对路径。早期 `*-run1`、`*-run2`、`*-run3` 保留首跑诊断。原 Probe 首次禁用 xdist 插件引发收集错误，修正仅恢复插件加载。首批具名 WS 到 129 时出现关闭，后分开匿名与具名验证。早期跨 SID Aside 使用了错误请求字段 `model`，改为公开的 `model_id`，此前上游未注册诊断仍可查。早期 archive 场景按 PY 文案检查活跃条件，R0 的 `pinned` 文案导致夹具失败，独立复验使用真实工作态与 409 判据。

R1 沿原会话使用同一设施，按任务约定创建名称以 `rp-A-control-` 开头的新树，用 `cargo build -j 2 --locked --bin wing-gateway` 编译，再用 README 中的 Rust 两条命令在新结果目录执行。先对比前置闸仍保持时的业务进入证据，再核查完整收口。PY 冷开在真正阻塞的文件系统调用中同步执行，证明没有容量拒绝且解释在场的不可重入区。Rust R1 独立 SID 必须同时到达实际文件打开闸。本轮不为其它历史读、WS 出入全局队列预算、Suite 容量或真实 OS 全失败面下断言，分项见 `decisions.md`。

## 审查后的最终复验

下表的四次最终运行都实际使用设施代码 `c5edb16ac80ab921a072bb38a26f8a8639fe1785`。最终 Git HEAD `7d86b00984f066282794ac4807a7eb4855c2722c` 只追加说明文档。每次产物内有可直接执行的 `command.txt`、`facility.sha`、`gateway-source-tree.sha`、`gateway.sha256`。`evidence-final.sha256` 的 239 条校验成功。

| 用例 | PY | R0 | 最小独立复现 |
| --- | --- | --- | --- |
| 异 SID 慢历史 | 前四个响应 200 且零窗口，第五个同量级大历史 200 | 第五个 503 `session response encoder is busy`，首错前 15 项 HTTP 成功 | `control --case slow-history` |
| 同 SID 慢历史 | 两条零窗口时第三条完整 200 | 第三条 503 同上，首错前 3 项 HTTP 成功；RST 后另一条仍受阻，两端都能完整 200 | `control --case slow-history-same` |
| 归档活跃主回合 | 409，放闸后保存再归档，归档后写 404 | 同判据通过，活跃拒绝文案 `while pinned`，原字节保持 | `control --case archive-race` |
| 大结果 Wake | 大小两条均 `done/1`，两目标各调用一次 | 大源已持久完成，目标无调用，触发器 `failed/0`，`wake signal exceeds handoff capacity`。小源 `done/1` | `control --case large-wake` |
| 冷开 | 一个同步文件打开闸占住事件循环，释放后 5/5 恢复 | 四个不同 TID 先到闸，第五个 503 `too many histories are being opened`，首错前 15 项 HTTP 成功，已恢复 4/5 | `control --case cold-open`，PY 加 `--python-baseline` |
| 同 SID Aside | 9/9 到闸并完成，重复 ID 400 | 4/9 到闸并完成，第五个 503 `session response encoder is busy`，最终首个意外错误前 4 项 HTTP 成功 | `control --case aside-same` |
| 独立 SID Aside | 65/65 到闸并完成 | 4/65 到闸并完成，第五个同为 503，首错前 65 次 create 成功 | `control --case aside-global` |
| Aside 取消 | 一项 409/failed，另一项保持到闸未放再 200/done | 同判据通过 | `control --case aside-cancel` |
| 匿名 WS | 257/257 活跃，边界两会话业务完成 | 256 个存活，第 257 次握手 503，正文为空，边界已接纳会话成功 | `control --case ws-257` |
| 具名 WS | 129/129 活跃，边界两会话业务及工具成功 | 128 个存活，第 129 次 HTTP 升级后在欢迎前 1011 `tool host attachment unavailable`，已接纳边界工具成功 | `control --case ws-named-129` |

最终 `py-control-final/summary.json` 为 10 过，退出 0。`r0-control-final/summary.json` 为 2 过、8 个可归因的行为偏离，退出 1。两侧 `*-probes-final/junit.xml` 各 20 过，退出 0，原始材料逐条核验在 `artifacts-check.log`。`B/S/N` 处置索引见 `ledger.md`，审查原件 `review.md`。未来按相同公开输入、命名空间和默认限制重跑，不追跑 R1 或其它组的进度。
