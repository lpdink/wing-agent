> 来源 `S/mission.md`，原件第 1–8 行。历史材料仅供参考。 · [总览](../README.md) · [来源清单](../SOURCES.md)

> **历史任务或流程文字**
>
> # Wing 原生 Rust gateway 无人值守交付 〔阶段代号〕
> 用户明确授权设计实施测试，只有 Manager 能推一个分支。所有下级不得 push、开 PR、合 develop、部署、触碰承载编排的网关及真实数据、提问用户。自行决定合理解释并记录。任务根 〔本地路径〕，下称 T。主仓 〔本地路径〕 只读。已 fetch 并锁定 BASE 3969411147d84ad89946a90a1cc1a3e16a94dc95。执行本机 scripts/dev/new-worktree.sh 时为该命令显式设置 WING_WORKTREE_ROOT=〔本地路径〕，唯一名 rg-S号-步骤，精确提交为 base，复用缓存。16 核 93Gi，常规编译单树 CARGO_BUILD_JOBS=2。测试子进程隔离 HOME、WING_HOME、会话路径、端口和编排身份，用绝对路径保留编译工具缓存，不改 wing 编排命令的连接环境。各级读 AGENTS.md 及本地适用 skill，本任务覆盖通用流程。
>
> 目标是独立原生 Rust wing-gateway 直接替换 Python Gateway + Agent Runtime，原版 CLI/TUI/ACP/SDK 及 HTTP/WS 客户端、磁盘与配置不变。以 BASE 真实代码、序列化、数据与 Probe 为准，禁止改调用方、伪造、代理、双写、按接口回落或运行依赖 Python 网关。保留 Python 树回退。唯一放弃 Python 用户 Hook 扩展，Rust 当它不存在，无加载探测告警占位或替代系统，保留内部中断清理生命周期。无前后端合并、Code Mode、QuickJS、通用插件。禁止为测试绕开真实性或损害安全。协议 fixture 由真实 Python 序列化产生。错误必须可见。
>
> 会话内有序、会话间并行，明确所有者、持久化确认、取消与过载。同步 I/O、SQLite、重 CPU 放明确执行边界，禁止阻塞共享 Tokio、跨会话大锁与无界队列。只向真实订阅者投递，隔离慢消费者。尽早测慢盘、长历史、集中 Wake。首要实链启动→创建→send→假 Provider 流式→真实工具→done→重启恢复。按提交滚动集成。
>
> 各组编译、cargo test --locked -p wing-gateway 相关测试、静态检查、关键 Probe、失败回滚场景。每组自带充分单元测试，生产行覆盖目标至少 90%，含入口。S1 独立全局门槛包括干净 cargo build --locked --release --bin wing-gateway 实启，-H/-p/配置/发现/退出/重启，BASE 客户端与 SDK，独立 BASE 原版及仅调整 Hook 两套 WING_GATEWAY_BIN=<绝对 Rust 路径> make test-probe 二进制摘要与启动证明，所有非 Hook 必过，无整文件排除、后端特判、弱化、新 skip/xfail、放宽超时。cargo llvm-cov 只计全部新后端生产代码单元测试，分子分母与各模块缺口，不混前端、Probe 或外部集成测试。make check、make test 默认结果单列。隔离副本 Python 写→停→原版 wing 用 WING_GATEWAY_CMD 启 Rust 续聊工具订阅 Wake 重启→停→切回 Python 验证，无并写。多会话长历史工具集中唤醒控制延迟实测。日志台账报告仅仓库外。
