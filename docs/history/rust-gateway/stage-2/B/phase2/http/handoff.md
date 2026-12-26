> 来源 `T/B/phase2/http/handoff.md`，原件第 1–27 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B HTTP 第二批返修交接

上游 `9e39af82ff9666dd13209277ace1d085657c6ef0`，交付 `515bff4bff74592361c0fd661b0d0600b23b37b5`。设施独立 Git `313b89f84115dece9658fa72b29aaa737cb7d993`，位于本目录 `fixture/`。唯一 Python `3969411147d84ad89946a90a1cc1a3e16a94dc95`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。永久提交只改 `platform/http_tcp_tests.rs`。工作树干净。原审查 B-http-07/B02、正确 B4、架构 B6、B-join-G05 和 NSS、性能逐项记录在 [decisions.md](decisions.md)。

## 产品复验

- 永久新增测试 `split_chunked_upload_preserves_headers_trailers_and_pipeline_auth` 走真实 TCP 和 `app_router` 鉴权。分割 Authorization、chunk extension 及 trailer。以服务端确认首块为尾块释放条件，检验头值和顺序、trailer、正文，及同连接下一请求不能继承授权。原有 529 在途、上传取消和两慢读连接、keep-alive、错误、解压及 WebSocket 升级清理全部保留。
- 在镜像 namespace 系列中实测 R0、当前 D+B、最终产品与 PY 的相邻 HTTP 长度。正常授权、401、坏头 400、pipelined 401→200、授权 WS 回到 connected 均通过。产品仍有 101/150 头 431、425984 B 字段 431、65535 目标 414、65536 目标 414，以及 trailer/extension 16 KiB 的提前读失败。PY 对应输入为 200、200、200、400、实际进入业务校验。原始证据 `logs/{r0-tcp,base-exact,py-exact,delivery-exact}.log`。
- 新复验两条真实 POSIX 入口。平台 cutback 和 D 主启动均能解析要求超过 1 MiB 缓冲的合成记录，再遇到该真实进程持有的夹具文件锁并返回 75。D 实际 EIO 输出 InputOutputError，平台输出原 errno 5。不存在的记录两者保留失败。真实被占端口 errno 98、64 硬软 FD 限制下 accept errno 24。既有 holder UTF-8/ESC 长值及 64 KiB/+1 测试在本轮平台 suite 通过。原始证据 `logs/{r0-nss,nss-base-final,delivery-nss,py-nss,delivery-os,platform-tests}.log`。
- A 原具名第 129 条错误由新导入的 R0 工件复现，128 条具名连接保持且第 129 条 1011。交付版第 129 条收到 `connected`。2,097,166 字节 JSON 在交付和 PY 均到 Settings 实际校验。D `config/routes.rs` 原生 settings 已禁 extractor 上限。配置修改发布的同步收据留该域现有合流证据。本轮没有更改 D 或 RetryPolicy。证据 `logs/{r0-hosts,delivery-hosts,py-settings,delivery-settings}.log`。
- 测量同形预置 16 会话后同时驱动 96 次合成 Provider 回合及真实 WS。控制组仅预置，48 个原生 wire 线程。起点和交付正压窗均 2544 个原生 wire 线程、2400 帧，墙时分别 3.062s 和 3.083s。早一份基线新建会话并行订阅即遇已有 C 投影忙 503，原始失败仍保留 `logs/base-flow.log`。预置之后的活跃并发仍为 16，不用来声称 C 已合流。该实测说明线程创建频率，未分离线程创建本身的成本。共享 `blocking::spawn` 涉及 HTTP、WS、会话端口和跨域同 SID 次序，未在 HTTP 单步引入队列或额度。证据 `logs/{base-flow-control-stdout,base-flow-warmed,base-flow-warmed-stdout,delivery-flow,delivery-flow-stdout}.log`。

## 锁定依赖实验与尚未可合入的边界

`logs/experiment-checked.diff` 是 Hyper 1.13.0 与 http 1.5.0 的隔离源码差异。用锁定 crate 副本和 `git archive` 的网关源码进行交叉测试。沿 Hyper 原有解析路径动态增长 server 请求头槽，解除默认请求头聚合读缓存上限，并让原来的写端缓冲方案持续生效。保留 URI 语法验证，精确采用 PY 的 65535 字节边界和过界 400。服务器 decoder 的 trailer/累积 extension 默认额度分别解除，状态机的 CRLF、数值和 trailer 字段验证仍在。这个实验得到下面的独立结果：

- 150 头、425984 B 字段、请求目标相邻边界、17000 B trailer/extension 值和跨 chunk 累积在真实实验网关与 PY 的已测行为相同。非法头 400、授权与 401 pipeline 和实际 101 升级保持。真实慢端、活跃上传在关闭后继续、peer 取消和升级 drain 的 9 项 HTTP 测试通过。`logs/experiment-checked-tcp.log`、`logs/experiment-platform-http.log`、`logs/experiment-checked-build.log`。
- 实验解开解析槽后，底层 `http::HeaderMap` 明确在 24576 个不同头字段处有表示边界。24575/24576/24577/26000 在 PY 均 200，实验 200/200/431/431。实验用 fallible insert 返回实际表示错误，后续独立 health 正常。正常 `HeaderMap` 的类型仍是共用表示。`logs/{py-map,experiment-map}.log`。
- 两条可移植接线均有当前范围阻塞。共享替换 Hyper/http 源会进入旧客户端 `wing-api-client` 的 Reqwest 树。仅用网关 `Cargo.toml` 引入同版不同源则产生类型身份分裂。实验对 `hyper::upgrade::OnUpgrade` 和 `http::Uri` 做确切调用后分别得到 E0308。现有 AXUM、Hyper-util、Fleet 与升级 handler 在同一类型上交接。可复验 `logs/{hyper-reverse-tree,http-reverse-tree,experiment-http-reverse-tree,dependency-identity-verified}.log`。实验对 Hyper server 默认行为的修改需要在独立可部署入口中选择开启，保留其他调用方的显式配置。共享的 URI/header 类型与客户端保持要求还需要一并处理。产品 Cargo/锁文件保持原样，锁定依赖实验路径只存在本步骤 E。

## 命令

在 `〔本地路径〕`，`E=T/B/phase2/http`，`P=〔本地路径〕`。隔离包装 `"$E/fixture/run"` 新建 PID、用户、网络 namespace、仅启 loopback，然后清除额外 capabilities。测试 home、`WING_HOME`、会话根和端口独立，清除编排身份，cargo jobs 2。二进制复制到 `E/isolation/` 固定来源，测试 fixture 按上述 Git SHA 冻结。

1. `"$E/fixture/run" cargo build --offline --locked --bin wing-gateway`。`cargo fmt --all --check`、`cargo clippy --offline --locked -p wing-gateway --all-targets -- -D warnings`、`python scripts/ci/comment_budget.py` 和 `git diff --check` 通过。`cargo test --offline --locked -p wing-gateway --no-run` 后固定工件，在同 wrapper 执行 `final-lib-tests platform:: --test-threads=4 --nocapture` 与 `final-main-tests --test-threads=4`，用 `nss.so` 的合成账号覆盖测试里的账号读取。117 项平台测试、4 项入口测试全过，平台 suite 覆盖慢读、断连、鉴权和真实升级。整组全包与覆盖另由接线执行者处理。证据 `logs/{final-build,final-test-build,fmt,clippy,verify,platform-tests,main-tests}.log`。
2. `"$E/fixture/run" "$P" -B "$E/fixture/tcp.py" py - <新标签>` 或 `rust "$E/isolation/wing-gateway-final" <新标签>`。相同脚本分别用于 R0 工件和起点工件。`hosts.py`、`settings.py` 同参数形状，R0 具名模式传 `r0`。`os_errors.py <根外工件>` 运行实际端口占用及低硬 FD 限制。`nss.py <根外工件> <阶段标签>` 和带 `LD_PRELOAD="$E/isolation/nss.so" TEST_NSS_HOME="$E/isolation/home"` 的 `nss_py.py` 分别验证两语言路径。两个 fixture C 共享对象用 `cc -Werror -Wall -Wextra -shared -fPIC` 构建。`flow.py <根外工件> {control,flow} <新标签>` 输出完整回合及线程计数。
3. `"$E/fixture/run" python -B "$E/fixture/prepare_parser_experiment.py" <新 scratch 路径>` 生成确切锁定依赖差异和项目副本。进入该副本的 `workspace`。对 Cargo 传 `--config 'patch.crates-io.hyper.path="<scratch>/hyper-1.13.0"'` 和 `--config 'patch.crates-io.http.path="<scratch>/http-1.5.0"'`，首次 `build --offline --bin wing-gateway` 生成 scratch lock，再加 `--locked` 复验。带这两条参数运行 `test --offline --locked -p wing-gateway --lib platform::http:: -- --test-threads=4 --nocapture`。同一 `tcp.py` 和 `header_map.py` 使用 `experiment <scratch 产物> <新标签>`。从原树调用 `check_dependency_identity.sh <scratch> <只用于负控的新目录>` 会先复制原 locked graph，再对预期 E0308 的两个类型分支验收。所有实验日志仅留 E，实验依赖变动不属于产品提交。
