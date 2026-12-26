> 来源 `T/D/round4/tools/ledger.md`，原件第 1–16 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D-tools 第四轮台账

| 对象 | 身份与绑定 |
| --- | --- |
| 原执行者 / 父 | `〔会话标识〕` / `〔会话标识〕` |
| 工作树 | `〔本地路径〕` |
| 入场 → 产品 | `e259ae67816dbe5a2f39b8a61be2821a6af67bd5` → `f495a9741d0b3d014ff2cf70bb71363299a9753e` |
| 行为 / 负对照 | PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772` |
| 冻结设施 | `a1a14f301c5d5014bb94e11c67d911ef3e005c14`，父 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23` |
| 生产 ELF | `dada2a730b0858c7514077e9e519814ea2ee80b584f471aad93d50a7abcea4da` |
| 入场及候选观察 ELF | `f16684ae0956d618013cb5c63220a9479e947560fe1f0bff2a862815175fe639` / `4f18b1da33d8934363838b4a11dccbe91d7ac3f4c38f833c78e105cdaeaf561f` |
| R0 观察 ELF | `31dc876c563773817a99b22cd762e421ee3a5202a7b2a07dc86a506319705f0a`，与 C 冻结原件一致 |

原整组双审与本域单审结论继续保留。本轮无新审查和派发。读入任务、A/D/C 交接及 C 阶段二原始物理证据。构建各自用独占 build/target，jobs 2。真实网关复验使用私有用户、PID、网络、mount、HOME/WING_HOME、会话目录和短 socket，进程环境与编排隔离。

首个设施错误是依赖枚举命令未传 PYTHONPATH，未启动网关。保留 原件（`logs/py-inventory-no-path.log`）。候选初次 `fm` 的检查点只要求本域作业完成。保留该观察，正式 `fmx` 用同一 ELF 同时等待 C 原路径及新断言。原断点、真实 OS 失败和所有有效后置断言见 [交接](handoff.md)、复算（`logs/readout.json`）。唯一常规门禁失败是 B 既有 Clippy dead code。本域 180 项工具与 4 项原生执行器测试均通过。
