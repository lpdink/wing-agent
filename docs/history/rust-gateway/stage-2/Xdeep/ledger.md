> 来源 `T/Xdeep/ledger.md`，原件第 1–22 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# Xdeep 台账

- 原轮 SID `〔会话标识〕`，唯一上游 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。Provider 中断时 HEAD 仍为上游，66 个已跟踪文件有修改，另有两个本轮新文件。恢复后原样保留，直属子会话查询为空，无旧 Reviewer 或回执。见 `recovery-children.json`。
- 原轮锁定构建、fmt、同字节 Python/冻结上游/Rust 对照、真实回切与 EIO 验证、两线程普通及插桩单测产物均尚在。继续使用该组独立进程、网络、PID、HOME、WING_HOME 与会话根。保留原日志，增写恢复证据。

- 冻结 `56c4a4e999488f9af5433300e0e222eea59b44fc`，上游 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。工作树干净。

- 唯一正确性 Reviewer `〔会话标识〕`，冻结 `56c4a4e999488f9af5433300e0e222eea59b44fc`。派发回执确认直接亲子、同只读工作区、〔执行身份〕、Bash/Read/Write、默认 done,ask。立即长等。

- Reviewer `〔会话标识〕` 首次 wait+自动 done 同轮去重，结果 `error_during_execution`，未生成报告。沿原 SID 恢复同轮冻结审查。

- 原 SID 恢复的 Reviewer wait 与自动 done 同轮收口，报告 5 B、5 S、4 N。冻结上游单独复现全包三项失败，大首帧条目单独通过。进入实测返修，无二次审查。

- 第二次 Provider 中断后核实审查已收齐。冻结 `56c4a4e9` 和 18 个返修文件原样恢复，未再派审。

- 追加返修 `c7ee905ed3047eba480dc12b31a267644c253f4f`。真实标量、同连接订阅、双 Provider 和四项精确回归已完成。严格 Clippy `-D warnings` 通过，剩 Cargo 既有 manifest 提示。

- 第三提交 `8880f9c682ba65da4f6e0054498d9d2b2be0a92d`，catalog 使用原生独立首行读语义；锁定构建、严格 Clippy、2 项 catalog 域单测及 14 例同字节时间对照通过。唯剩首扫标题同一线程原生余量动态变化。

- 最终覆盖 93.0%（1493/1606）。插桩全包 1159 通过、4 失败、5 忽略。大首帧未插桩单跑通过，插桩单跑复现超时。

- 最终冻结上游插桩大回放在相同 `/api/session/subscribe` 及 5 秒线上复现超时。四项全包红均归因。最终工作树干净，原 Reviewer 已静息。
