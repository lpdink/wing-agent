> 来源 `T/B/http/rework.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

你是原执行者返修，已由调度将自己原工作树无冲突快进到唯一整组双审 SHA 3c8fafbb865439ae8a452624a6e9ebf9f12eba17。从此 SHA 追加规范 commit，不切分支，不再派人、不复审。原前缀、T/mission.md、T/decisions.md 和原执行/隔离/禁止项全适用。T=T。读 T/B/{architecture,correctness}/review.md 两份真实报告和相关源代码，按下述分工修本组 B/S 并以 PY、受控反例及回归证据说明处置。无明确 PY 依据不增资源策略，不改客户端和公开协议、不改依赖/锁文件或外组。遇到跨域不可解以最小实证列待决，勿伪造兼容层。每项写入自己原步骤目录下 group-fixes.md 和补充决策表 group-decisions.md，说明两个报告的编号、命令、日志、SHA、结果、风险、交接。测试前置仍受控，打到真实链路，按 mission 隔离构建测试静态，整组最终整包和覆盖另由接线执行者承担。务必核对 scope，干净交付 SHA、实证、风险、待决，禁止复审，勿等其他组。
本轮独占 platform/ 除 ws/，main.rs。负责架构 S3/S4、正确 S5/S6 B 平台部分。日志正常线程和双线程启动失败、启动前已有真错可见、保留正常日志策略与输出，NSS 与 holder 读限/展示长值边界，真错误及故障注入。D 原生 config、provider 等另列交接，Cargo 解析依赖不改。保留原有握手、错误和协议。
