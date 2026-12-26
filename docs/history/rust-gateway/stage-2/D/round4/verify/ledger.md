> 来源 `T/D/round4/verify/ledger.md`，原件第 1–7 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D 第四轮组合验收台账

- 原 SID `〔会话标识〕`，工作树 `rp-D-verify` 分支 `verify/rp-D-r2`。上游 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`，交付候选 `6f875fcca82e8ffcd9a40414f57c65e8dd67dc35`，设施 `35aec7afd9db08023f7bedd1723a3353e3522ae9`。R0 与锁定 PY 的证据、原编号分别列在增量决定。 产品与双亲（`logs/product.txt`） · [决定](decisions.md) · 设施入口（`verification/ROUND4.md`）
- C phase2 `edfb9e0dfe3de004434ec9c5937f02d4155f7e23` 和六路冻结设施各独立复制。锁定 PY 新建 venv。标准产物在插桩前复制并绑定哈希。观察代码只应用到精确 Git archive，保留逐文件 diff 和独立 ELF 哈希。短路径内各命名空间运行产物随后原样移入 `evidence/`。 来源（`logs/facility-pins.txt`） · 标准（`logs/standard-elf.sha256`） · 观察（`logs/observed-elf.sha256`） · 观察增量（`logs/observed-overlay.diff`） · 归档映射（`logs/archive-paths.tsv`）
- 五套原规模矩阵与扩展观察分别通过，所有关键放闸前状态由独立脚本复算。各组结果路径在 `logs/observed-*.group.log`、`logs/dns-lifetime.log` 和 `logs/timeline-readout.json`。 [实测交接](handoff.md)
- 标准锁定构建、fmt、diff、注释与自检通过。相关 485/485，入口 4/4。全包首轮 1172 过、1 败、5 ignored，strict Clippy 101，插桩 1170 过、2 败、5 ignored，单独原 Settings 断连测试通过。D 行覆盖 29836/32190，92.69%。 标准出口（`logs/standard.log`） · 相关（`logs/related.log`） · 覆盖（`logs/coverage.log`）
- `cold_order` 首次没有向夹具提供 `WAKE_GATE_LIBRARY`，Python 在网关启动前因环境键缺失退出。保留原件，构建原 C interposer 后新目录首次执行真正冷读闸并通过。其余 stock 组、审计压力、C 64 Todo 与 DNS 生命周期均通过。 冷闸首败（`logs/wake-cold_order.log`） · 真冷闸（`logs/wake-cold-order-physical.log`） · Todo（`logs/todo-audit.log`）
