> 来源 `S/S1/handoff10.md`，原件第 1–49 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# S1 第十批全组合流验收

**`c3178e466ec8a2a4cbfba80e3c16c363144886d9` 仍未通过原生替换准入。** 两套正式结果有 47 个不同失败节点。独立 Hook 验收树上轮 33 项中 15 项转绿，18 项仍失败，未新增失败。没有产品或测试改动，无可合并增量。按 r10（`r10.md`） 继续两位原 〔执行身份〕 的已审任务，未再派审。

## 可直接分派的失败

全部失败与首断言（`full10/failures.tsv`） · 逐节点归属及原件（`full10/by-owner/`） · 与第九批同树 33 项逐条对照（`full10/prior-assembly9-hook-33.tsv`） · 另与 full9 原树对照（`full10/prior-full9-hook-33.tsv`） · 全量逐项结果（`full10/node-pairs.tsv`）

| 责任组 | BASE 失败 | Hook 失败 | 当前两树共同的首失败 |
|---|---:|---:|---|
| S0（`full10/by-owner/S0.tsv`） | 3 | 0 | — |
| S1（`full10/by-owner/S1.tsv`） | 1 | 1 | Python 宿主 coverage 检查要求 −9，实际 SIGUSR1 后 −10 |
| S2（`full10/by-owner/S2.tsv`） | 1 | 0 | — |
| S3（`full10/by-owner/S3.tsv`） | 7 | 0 | — |
| S4（`full10/by-owner/S4.tsv`） | 15 | 7 | 两条 Aside、拒收输入错误详情、两条压缩错误详情、两条优雅关停退出码 |
| S5（`full10/by-owner/S5.tsv`） | 0 | 0 | — |
| S6（`full10/by-owner/S6.tsv`） | 3 | 3 | 并行 Bash 迟加入仍见已停工具，退休工具 Explorer 引用被拒，媒体错误文案 |
| S7（`full10/by-owner/S7.tsv`） | 12 | 2 | 两个 workspace 参数下预览资源冲突均未抛出期望错误 |
| S8（`full10/by-owner/S8.tsv`） | 5 | 5 | 三条 Python 日志来源、Memory 请求超时、手动压缩 outliers 计数 |

两树共同的 18 项中有 6 项首个失败依赖 Python 行为，详见下方补证。其余 12 项需按原断言定位，含两项波动。全部失败仍计入准入，29 个仅 BASE 的节点保留原证，不按差集自动豁免。

- Aside（`full10/aside-wire-proof.json`） 两条均在两树全量失败，取样时未见结束帧，四份归档均有相同请求的 `aside_done`。两树各七轮、每轮两项 定向结果（`full10/aside-samples-all.tsv`） 共 27 过 1 败，仅 Hook 工具场景复现一次。具体时序原因待 S4/S0 核对。
- 八项 B3（`full10/b3-observations.json`） 在本批 Hook Rust 和冻结 BASE Python 均通过。七项准备闸有实际线程认领。双协议重连、替换及取消首 drop、迟退通知及指标和清洁后继、装配恢复均越过旧失败点。两树归档文件五项全过。通过范围限已达到的原断言。

## 构建和正式过程

空 target 构建（`full10/batch/release.provenance.json`） 4m02s 首次退出 0，tree `afb700e3f551e12f2a6fe0bc66b7ad06961fb0cc`。原生 ELF（`full10/batch/runs/release-01/target/release/wing-gateway`） SHA-256 `5b771a12edf782b8ed382b0d76b5b4ce7ca427e3c5a7b27b3dff43f42979677c`，共享 绑定（`full10/batch/binding.json`） SHA-256 `f25c76fe24593345786a6d0e92e52b219be4f0841f81f831408c917edf4cf3ca`。

首轮 `formal-01` 两套 Make 在前置 `build-probe-wing` 找不到 Cargo，pytest 未启动。宿主 `/usr/bin/cargo` 的链接目标位于被遮盖的目录。保留 首次 BASE（`full10/batch/runs/formal-01-base/probe.log`） 和 首次 Hook（`full10/batch/runs/formal-01-hook/probe.log`），仅在私有 PATH 放入与原系统包逐字相同的 Cargo 1.100.1（`full10/toolchain/recovery.txt`）。`formal-02` 使用同一 ELF、原命令和两棵冻结树完成全量。

| 树 | 通过 | 失败 | 既有跳过 | 候选实际监听 |
|---|---:|---:|---:|---:|
| BASE `3969411147d84ad89946a90a1cc1a3e16a94dc95` | 1019 | 47 | 1 | 653 |
| Hook `345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac` | 1048 | 18 | 1 | 656 |

每树 1067 同序、24 workers、120 秒，Make 2、pytest 1、原 proof 1、清理 0。65 个失败均在 call。过程与清理证据无缺口，采集 0、独立准入 1（`full10/sequences/formal-02/admission.json`）。每树 9 次冻结 CLI，固定 Python Fleet 各 5 次监听单列。

## 首链和 Python 专属断言

实链与固定来源（`chain10/report.md`） 的新建 49 步和同 SID 迁移 67 步通过。原版 CLI/SDK 实际创建、发送、假 Provider 流式、真实 Write、ToolHost、订阅、done、Wake 单次、重启和锁交接均有原证。Python→Rust→Python 的同 SID 历史字节前缀 3444→8939→11226。真实 `EADDRINUSE` 回切保留历史和双锁，Provider 计数 1→1→2。

- 固定来源七项（`chain10/node-results.tsv`） 在 Python 全过，指定 ELF 方向三过四败。三条通过来自固定 Python Fleet，另有双端真 Rust 经 OpenSSH 的媒体、终端、WS 关闭、退避、三种 gzip 和真实远端证据。受控上游补测慢读断开与每主机 HTTP 100 路满额后 503，refresh、另一主机和释放槽位均验证。未据此推断全局容量。
- 三条 `.py` 日志原断言失败，独立 `.rs` 来源、级别、关联及并发隔离通过。Python SIGUSR1 刷盘 `server.py` 253 行、组杀 −9，Rust 同开关 −10 且无 Python shard，关闭采集后 −9。
- 关停原四项（`stop10/report.md`） Python 四过，Rust 两过两败。原优雅关停要求 uvicorn 自发 SIGTERM 的 −15，Rust 为 0。独立证明确认 HTTP 200、认证场景 admin key、数据库回写、删除 WAL/SHM、关闭监听且无强制终止。保留两项原失败。

## 复验与边界

双树命令（`full10/handoff.md`） · 首链及固定来源命令（`chain10/handoff.md`） · 关停复验（`stop10/report.md`） · 台账（`ledger.md`）。本轮三份清单共 46,674 项校验通过。第九批 full9 历史 ELF 在初核后从原路径消失，原因未查明，其余历史清单项与 assembly9 完整验证通过，详见 末次核验（`full10/source-checks-final.txt`）。没有重建或覆盖旧物。本轮仅交付实测证据，默认门禁、生产覆盖率和完整最终候选验收留后批重新绑定。
