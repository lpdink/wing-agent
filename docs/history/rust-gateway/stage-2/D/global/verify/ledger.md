> 来源 `T/D/global/verify/ledger.md`，原件第 1–6 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D 全局组合独立验收台账

- 原验证 SID `〔会话标识〕`，组合 `577af613db231ad9c7f9c870487549c2d2e97de9`，审查冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`。产品树仅验收。独立设施 `d08565b1598cc9009903cc01f9019f4dbd067b73`，标准与观察归档都用 jobs 2。记录来源、原始命令、哈希、精确观察差异及临时路径归档映射。 产品（`logs/source.txt`） · 设施（`logs/facilities.txt`） · 标准 ELF（`logs/standard.sha256`） · 观察 ELF（`logs/observed.sha256`） · 观察差异（`logs/observed-overlay.diff`） · 归档（`logs/archive-map.tsv`）
- 先保存未插桩 ELF。每案使用独占网络/PID、HOME/WING_HOME、短 AF_UNIX 或私有 `〔本地路径〕`，运行后回收。旧四轮有效原件保持原位置。 复现（`verification/GLOBAL.md`） · [逐号处置](global-disposition.md)
- 整包首轮 1207 过、2 败、5 忽略，入口 4/4，相关 598/598。严格 Clippy、locked build、fmt、diff、注释及自检通过。插桩库 1206 过、2 败、5 忽略，另一原设置断连用例单独通过，插桩入口 4/4。生产整体 61,501/66,783，D 30,492/32,988。 标准（`logs/standard.log`） · 相关（`logs/related.log`） · 覆盖（`logs/coverage.log`）
- 首败保留。Fleet 普通 HTTP 初次材料在该夹具私有 `〔本地路径〕` 挂载下被遮蔽，迁入独占任务根后才实际启动产品。PY 握手初次用普通入口缺少 SansIO 的端口见证，换原 `py-local.py` 启动器。Fleet 设置观察首轮误用未定义 `LIMIT`，使用原 HTTP 客户端和物理超时后完成。冻结 S2 部分初次因 `--head-profile frozen` 参数错误未启动，使用原有效 `fixed` 预期。前版 Provider stock 脚本在证据字段写了旧 SHA，逐案 ELF 哈希都与本轮标准 ELF 相同，原件保留并有精确再绑定。 HTTP 初件（`logs/stock-http.tsv`） · PY 初件（`logs/stock-ws.tsv`） · 设置初件（`evidence/config-fleet/run.log`） · 冻结初件（`logs/comparison-fleet.tsv`） · 产物复算（`logs/archived-readout.json`）
