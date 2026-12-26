> 来源 `S/interfaces.md`，原件第 1–14 行。历史材料仅供参考。 · [总览](../README.md) · [来源清单](../SOURCES.md)

# 归属与依赖表 v1
统一 crates/wing-gateway，包与 bin 名 wing-gateway。以下路径以该 crate 的 src/ 为根，含各自单测。跨域公共接口由 S0 薄层定义，按 BASE 行为，避免循环及全局可变状态。其它组拥有本域公开门面、业务路由实现，由 S0 显式装配注册。骨架仅 S0 建必要模块入口，后续域内文件归各组。S0 交付契约写 〔本地路径〕，经 Manager 按 SHA 分发。变更需求在各账本与结果列明，禁止直接联系同级。精确上游交接，切勿等整组。

|组|独占|依赖与输出|
|---|---|---|
|S0|Cargo.toml/Cargo.lock、crate 清单、根文件、platform/、公共边界、入口服务组装、HTTP/WS 传输鉴权分帧背压健康启停、跨域集成|BASE→最小骨架→按各域 SHA 续派集成|
|S1|仓库内 docs/rust-gateway.md 及必要独立验证材料，Hook 差异仅隔离验收树|BASE 清单客户端 Python→候选实测→最终门槛|
|S2|storage/，文件内存存储、历史链、元数据、媒体物理布局、spill 存储、归档压缩恢复、SQLite 基建迁移|BASE 核对→骨架→供 S3/S6/S8|
|S3|session/，会话所有权、收件箱准入、创建冷恢复、状态列表订阅回放分叉回退逐出标签血缘 API|BASE 核对→骨架与 S2/S4 边界→供 S0/S8|
|S4|agent/，ReAct、Turn、调度、Ask、steer、中断收口、上下文窗口、压缩、aside、溢出、请求快照|骨架→对接 S3 顺序、S5 流、S6 工具|
|S5|provider/，OpenAI 兼容和 Anthropic、流式、模型请求、媒体投影、超时重试、连接池、缓存探针账本|骨架→供 S4，配置取自 S7|
|S6|tools/，内置工具权限、远程 SDK toolhost、子进程取消清理、工作区文件与媒体 API、终端|骨架→供 S4，媒体落盘 S2|
|S7|config/，配置文档设置 setup 热更模板模型绑定命令资源发现系统 API Fleet|骨架→供平台和各域|
|S8|services/，Wake、Memory、Dream、历史索引、审计用量指标日志后台|骨架→S2 DB 与 S3 事件和投递，拆独立 Executor|
