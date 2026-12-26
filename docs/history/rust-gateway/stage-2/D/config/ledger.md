> 来源 `T/D/config/ledger.md`，原件第 1–19 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/config 台账

| 角色 | 工作树 | SID | 派发与核对 | 模型和工具 | 通知 | 起止 SHA |
|---|---|---|---|---|---|---|
| Executor | 〔本地路径〕 | 〔会话标识〕 | 2026-12-25 03:33 +08:00，核对于 2026-12-25T03:59:42,264596610+08:00 | 〔执行身份〕，Bash / Read / Write / Edit | 以入口回执为准 | a97bd697550c1f79ef5fb9ee933c834252755772 → 146cf697e841b7a4e08d89b1b8eb94b310d5b342 |

Python 基线 3969411147d84ad89946a90a1cc1a3e16a94dc95 已归档至本材料的 py-baseline，使用锁定依赖，补了仅用于构建归档包的版本元数据。探针源和 SSH 桩由本材料的 verify Git 库冻结。R0 构建产物和 PY、R0、R1 原始网关日志在本目录。

独立正确性 Reviewer `〔会话标识〕`，直接上级 `〔会话标识〕`。派发 2026-12-25T04:04:20,993317771+08:00，会话起点 2026-12-25 04:04:20。工作树 `〔本地路径〕`，HEAD `5f5775e00e6f3407e814e182df77fb43646a68fd`。模型 `〔执行身份〕`，工具 AskUserQuestion, Bash, Edit, Read, ReadImage, Write，默认通知 `done,ask`。回执与 info 已核。

独立审查在 2026-12-25 04:15 +08:00 收口，wait=idle/success 与默认 done 信封去重。报告判定需返修，6 B / 4 S。产品返修 SHA `146cf697e841b7a4e08d89b1b8eb94b310d5b342`，冻结验证设施 `79019ebbb981960a88500ea6b36b407ef05d0a25`。配置域 93 通过。审查处置详见 review-disposition.md，仍有深层设置解析阻塞和 HTTP 表示边界待接线。未进行复审。

原 SID `〔会话标识〕` 返修收口 2026-12-25T05:02:16,192314306+08:00。工作树 `〔本地路径〕`，起点 `c97a381b164b085a689eeb27b7c870d478adb842`，交付 `b601787adb3258bf5029fb66f7e43a089d69e12d`。模型 〔执行身份〕，验证 Git HEAD `3d2e3b42116214c285c50a1468ecbb69b7aef3b1`。本轮没有新派发，沿用已静息的原审查台账。config 94、provider 74 通过。PY / R0 / c97 / 返修实证和标准检查均在 `wide/`。仍需接线的数值表示见 D-config-20、22。

## 整组双审后的唯一返修

- 原 SID `〔会话标识〕`，产品工作树 `rp-D-config`，已审起点 `b601787adb3258bf5029fb66f7e43a089d69e12d`，直接提交 `88df13132b8a890026c890892752fb36492ff354`。产品仅 config，未派发、复审或接入其他产品祖先。
- 冻结验证设施 `214c0575d428632dd3a0884658e888df2d2dbef8`。`group/verified-*` 构建、96 项 config、Clippy、格式、差异和注释门禁通过。`group/product.sha`、`group/gateway.sha256` 绑定产品二进制。锁定 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 保留原样。
- `group/joint.sources` 记录只在材料里组装的两个提交，`group/image-{py,joint}.log` 保存真实上传、设置重载、WS 和上游图片字节。`group-fixes.md` 记录各条审查处置、解析表示差和跨域接线。早期失败日志与最终证据均保存在 `group/`。
