# 覆盖率：增量门禁 + PR 评论 + 集成覆盖率 A/B

PR 的门禁是**增量（patch）覆盖率**：这个 PR 的改动行必须有测试覆盖。每个非 fork
PR 的 CI 把「增量覆盖率（门禁）」与「总量覆盖率（参考）」贴成一条 sticky comment
（marker `<!-- wing-coverage -->`）。

集成覆盖率报告（marker `<!-- wing-probe-coverage -->`）比较 merge-base 与 PR head 的
probe 执行结果。详见文末「集成（probe）覆盖率」。

## 口径与阈值

| 项 | 口径 | 数据源 | 阈值的唯一来源 |
|----|------|--------|----------------|
| 增量 · Python | 改动行 ∩ 语句行（**行级**） | `coverage json` 的 executed / missing lines | `Makefile` → `PATCH_COV_MIN`（90.0） |
| 增量 · Rust | 改动行 ∩ DA 行（**行级**） | `cargo llvm-cov report --lcov` | 同上 |
| 总量 · Python | 语句 + 分支（coverage.py） | `coverage json` | —（参考，不门禁） |
| 总量 · Rust | 行 + 区域（cargo-llvm-cov） | `cargo llvm-cov report --json` | —（参考，不门禁） |
| 集成（probe） | 语句 + 分支，统计 `wing` 和 `wing_sdk` | `make test-probe-cov` → `coverage-probe.json` | —（单独计项，与 merge-base A/B，暂不门禁 —— 见文末） |

- diff 基线 = `git merge-base $PATCH_BASE HEAD`；CI 传 `PATCH_BASE=origin/<目标分支>`，
  本地默认 `origin/develop`。只看**已提交**的改动（工作区不参与）。
- **统计面** = 覆盖率产物覆盖的文件：Python 是 pyproject 的 `source`（`wing` +
  `wing_sdk`），Rust 是 workspace crates。只有面内文件的改动行参与判定；面外的
  代码（`scripts/`、`libs/wing_hooks`、探针等）不判定，但会在评论里**点名**
  （`unmeasured`）——测试文件按约定剔除（新测试行不判定是设计，不是盲区）。
- 90% 的定位是防倒退：给代码搬家（重构）、平台分支留出余量，同时挡住整块新代码
  裸奔。演练失败路径：`PATCH_COV_MIN=99 make patch-cov-python`。
- 无改动可执行行（纯文档 / 配置 PR）时门禁通过，评论注明该结果。直接调用判定脚本时，
  缺少覆盖率产物会写 `skipped`。`make patch-cov-python-json` 要求已有 `coverage-python.json`，
  缺少文件时直接失败。Python CI 导出失败时作业失败并跳过门禁，同仓且未取消的 PR
  会在评论中看到缺少 patch 产物的提示。git 基线解析失败会使门禁失败。
- **已知边界（增量口径天生看不见的东西）**：删除行不进判定——净删除测试行的文件
  会被点名（`removed_tests`，评论里提示人工确认），但**没有任何门禁会拦持续的
  总量劣化**。若要堵死这条演化路径，加一个明显宽松的总量下限即可（例如
  Python 90 / Rust 88，低于现状几个点）——当前刻意没加，总量只作参考。

## 判定与实现

- `scripts/ci/patch_coverage.py`：解析 `git diff --unified=0 -M <merge-base> HEAD`
  的新增行，与覆盖率产物求交 → 判定 + 写 patch json（`--out-json`，评论渲染的
  就是它——**展示的数字 = 门禁的数字**）；同时点名统计面外的改动与净删除的测试行
  （不判定，供评论展示）。`--selftest` 离线自检（diff 状态机、引号路径、两种覆盖率
  格式解析、判定边界、临时 git 仓库端到端），CI 在 python-check 里每次跑。
- `make patch-cov-python` / `make patch-cov-rust` 由既有 `.coverage` / profraw
  导出后判定。Python CI 导出 JSON 供评论和 `make patch-cov-python-json` 共用，
  Rust CI 直接跑 `make patch-cov-rust`。CI 通过 `PATCH_BASE` 指定目标分支。
- 为什么门禁放 check job：失败面贴在语言对应的检查项上（Python Check / Rust
  Check 红），评论 job 只负责渲染。

## Rust 覆盖率（cargo-llvm-cov）

- 工具链：`cargo install cargo-llvm-cov --locked` + `rustup component add llvm-tools-preview`。
  缺工具时 `make test-rust-cov` 硬失败并打印安装指引，不静默退化 —— 否则「跑过了」而门禁没有数据。
- 插桩产物在 `target/llvm-cov-target/`（`RUSTFLAGS` 带 `-C instrument-coverage`），与普通
  `cargo test` 的产物**互不通用**：交替跑两者会各触发一次整树重编译。因此本地日常测试走
  `make test-rust`（普通构建、不留插桩产物），**插桩只在 CI 与本地复现覆盖率问题时跑**
  （`make test-rust-cov`）。
- doctests 由两个 target 里各自的 `cargo test --workspace --doc` 兜住：cargo-llvm-cov 的 `--doctests`
  依赖 nightly 的 `-Z unstable-options`，stable 不可用。
- 集成测试 spawn 的子进程覆盖率**会被收集**（`CARGO_BIN_EXE_wing` 指向插桩二进制，
  `LLVM_PROFILE_FILE` 随环境继承）——e2e 的贡献没有丢，报告里那些按 PID 命名的 profraw 就是证据。
- HTML 报告：`make test-rust-html` → `target/coverage-rust/index.html`。

## PR 评论

- 数据流：`python-check` / `rust-check` 跑完测试各导出机器可读产物（`coverage json` /
  `cargo llvm-cov report --json`）与**门禁自己写下的 patch json** →
  `coverage-report` job 合并渲染（`scripts/ci/coverage_report.py`）→
  `scripts/ci/sticky_comment.py` 按 marker upsert。与门禁**同一次运行**，不重跑测试。
- 怎么读：主表「增量覆盖率（门禁）」两行（改动行覆盖 / 覆盖÷可执行 / 阈值 / 状态），
  下面折叠块逐文件列出**未覆盖的改动行**——补测试直接照它来；再往下是「总量（参考）」
  与分包 / 分 crate 明细（按覆盖率升序，低者在前）。`—` = 该侧产物缺失或未判定，
  「注意」区说明原因，并点名**统计面外的改动**与**净删除的测试行**（两者不判定）。
- 门禁红也发（评论要展示「低在哪」）；被并发取消的 run 不发；**fork PR 不发**
  （token 只读）——fork 的增量门禁照跑，只是没有评论。
- 阈值不在这条链路上重复声明：渲染脚本读 Makefile 的 `PATCH_COV_MIN`，patch json
  是门禁原样写下的判定。

## 本地复现

Python Check 和 Probe Check 依赖已提交的 `uv.lock`，安装时以 `--locked` 检查。
修改依赖声明时，运行 `uv lock` 并一起提交更新后的 `uv.lock`。`uv run` 默认会同步
环境，重新安装作为元包依赖的 `wing-cli`。本地复现这套 CI 环境时，先显式安装，
再为后续命令设置 `UV_NO_SYNC=1`。该变量也作用于 Make 配方里的 `uv run`。

```bash
uv sync --locked --no-install-package wing-cli
UV_NO_SYNC=1 make test-python-cov && UV_NO_SYNC=1 make patch-cov-python
```

```bash
make test-python-cov    # Python 测试 + 覆盖率（本地日常的 make test-python 不带 --cov）
make test-python-html   # 同上 + HTML 报告 → target/coverage-python/
make test-rust          # Rust 测试（普通构建，不留插桩产物）
make test-rust-cov      # Rust 测试（插桩构建）· make test-rust-html → target/coverage-rust/
make patch-cov-python   # 增量门禁（基线 PATCH_BASE=origin/develop，可覆盖）
make patch-cov-rust     # 同上（Rust；需先跑过 make test-rust-cov）
uv run python scripts/ci/patch_coverage.py --selftest   # 门禁脚本自检

# 离线演练 PR 评论（不联网、不贴出去）
python3 scripts/ci/coverage_report.py --python-json coverage-python.json \
    --rust-json coverage-rust.json --patch-python patch-python.json \
    --patch-rust patch-rust.json --out-md /tmp/comment.md
python3 scripts/ci/sticky_comment.py --repo lpdink/wing-agent --pr 1 \
    --marker '<!-- wing-coverage -->' --body-file /tmp/comment.md --dry-run
```

## 集成（probe）覆盖率

**为什么单独计项**：probe 每个场景起一个**真网关子进程**（`wing-gateway -p <port>`），
被测的运行时几乎全在那个进程里；单测覆盖率跑的是同一个解释器里的导入图。两者是
两套运行面，**不做并集**——并起来会让"集成面根本没跑到"这件事消失在一个好看的数字里。
统计面与单测**相同**（pyproject 的 `[tool.coverage.run]`：`wing` + `wing_sdk`），
所以两份读数可以直接对照，但它们回答的是不同问题。

**形状：A/B，不是与写死的基线比。** `.github/workflows/probe-coverage.yml` 在同一个
runner 镜像里跑两侧——merge-base（基线）与 PR head——各跑一遍各自那一版场景集，再由
`scripts/ci/probe_coverage_ab.py` 逐文件逐行求差。理由：写进仓库的基线数字会随场景集
/ 平台分支 / Python 版本漂移，很快就没人说得清它代表什么；同一次 run 的两侧只剩
"这个 PR 改了什么"。与 perf 的区别：覆盖率对「同一份代码 + 同一套场景」近确定性
（±0.1pt、行级 ≤3 行），所以**不做交错多轮**，一轮即可。

**报告主体是三个桶**，总量只用来判断"整体没塌"（`±0.2pt` 内标「持平」）：

| 桶 | 定义 | 该拿它做什么 |
|----|------|--------------|
| 新增未覆盖行 | head 才有的语句、且没有场景跑到 | **该补场景的清单**（将来门禁要盯的就是它） |
| 掉了的覆盖 | 两侧都有、base 跑到、head 不跑了 | 回归信号：改坏了某条链路/场景失效 |
| 新增覆盖 | base 没跑到、head 跑到了 | PR 打通的路径（正向） |

量级之下的差异不作结论：同 rev 校准（`--base-ref HEAD`）两次实测总量 0.0pt、行级
0/1/3 行与 0/3/15 行——那是时序相关场景（唤醒、逐出、中断、帧扇出）的抖动，所以
「不作结论」的门槛取 15 行。**这也正是它还不能当门禁的原因**：先把量级看清楚。

**采集链路**（`make test-probe-cov` → `scripts/ci/probe_coverage.py`）有四件事，缺一件
就"跑过了没数据"：

1. **子进程自动测量**：coverage ≥ 7.7 自带 `a1_coverage.pth`，只要
   `COVERAGE_PROCESS_START` 在环境里，任何 Python 进程（含网关）在 `site` 阶段就被
   追踪——产品代码零改动，也不需要 `coverage run` 包一层；
2. **`parallel = true`**：每个网关各写一份 `<data_file>.<host>.<pid>.<rand>`；否则后起的
   场景覆盖前一个的数据；
3. **刷盘信号**：coverage 只在进程退出时落盘，而 probe 的快收尾是 **SIGKILL**。
   `WING_PROBE_COVERAGE=1` 时引导脚本（`probe_coverage_boot.py` → `sitecustomize.py`）
   注册 `SIGUSR1`：`save()` 后自杀。probe 收尾先发它、再按原样组杀兜底。退出码仍是
   `-9`、仍不跑 lifespan ——**被测语义不变**；这条链路由
   `libs/wing-probe/tests/test_env_coverage.py` 钉在外部可观察量上（日志标记 / 退出码 /
   数据里真的有 `wing` 的行），并挡住三个模块间常量（环境变量名 / 信号）的漂移。
4. **pytest worker 刷盘**：`pytest_sessionfinish` 在 xdist worker 发回完成消息前保存当前采集数据，
   让合并阶段能读到 SDK 的执行记录。

**成本**：整套 probe（12 核 / 678 用例）22s → 46s（≈2×，插桩跑的是网关启动那一整张
导入图）；两侧各一遍 ≈2.5min（含基线侧 `uv sync` + worktree 物化）。数据文件合计约
150MB，合并后 ~0.9MB，只有 JSON 进 artifact。

**只在会被测面可能变化的 PR 上跑**（workflow 的 `paths` 过滤）：probe 只经 HTTP/WS 驱动
网关，`crates/**` 的改动不改变这份数字。纯前端 / 文档 PR 不跑、也不更新评论。

**已知边界**

- 显式 `kill_gateway()`（唤醒错过补发等）走的是同一条收尾序，采集开启时照样先刷盘
  再死——这些执行**计入**。
- 基线侧可能**不可测**：采集链路本身是被引入的代码，第一次落地时 merge-base 上还没有
  `test-probe-cov`。此时报告退化成"只有本 PR 读数"并注明，不当基础设施故障；
- 平台分支（`sys.platform` 上的实现选择）在 CI（ubuntu）与本地（macOS）之间会有差异；
  A/B 同 runner 已经消掉了这条，本地对 CI 的绝对值不要直接比；
- `libs/wing_hooks` 不在统计面内（与单测口径一致）。

**增量（改动行）也已经算出来，只是不判定。** 这一项复用单测增量门禁的**同一份实现**
（`scripts/ci/patch_coverage.py`：`git diff --unified=0 -M <merge-base> HEAD` 的新增行 ∩
覆盖率产物），只把数据源换成 head 侧的 `coverage-probe.json`、`--min 0` 不判定。评论里
那一节给出「本 PR 的改动行在集成面跑到多少」+ **未覆盖的改动行清单**（补场景直接照它来），
以及「不在统计面内、不判定」的改动文件。

全量表同时给出 `wing`、`wing_sdk` 各自的语句与分支合并比例，便于核对网关与 SDK 对
总量的贡献。

**为什么不能直接上 90% 的门槛**：集成面总量只有 78%（语句 82%），而且大量行（内部工具
函数、错误分支、平台分支）本来就不该由 probe 覆盖——它们的正确位置是 `libs/core/tests`。
同一把尺子会整片假红，也会把"为了凑数字去伪造产品写不出的磁盘/数据库现场"变成合规动作。
参考量级：`develop` 上一个改动 `context/compaction.py` 的提交，改动行在集成面是
**98.8%（79/80）**——说明「改动行」这一口径本身并不低，低的是全量面。定门禁前先用几轮
真实分布校准。

**下一步（未实施）**：把它做成门禁。判据已经齐了（改动行的覆盖 + 未覆盖行清单），剩下
两个决策：阈值形态（单一阈值 / 按目录分级）与删除场景、删除代码的归因。

**本地复现**

```bash
uv run python scripts/ci/probe_coverage.py --selftest      # 链路自检（不跑场景）
uv run python scripts/ci/probe_coverage_ab.py --selftest   # 对比逻辑自检
# origin/develop 的 merge-base vs 当前工作区（约 2.5 min）
uv run python scripts/ci/probe_coverage_ab.py --out-json probe-coverage-ab.json
python3 scripts/ci/probe_coverage_report.py --json probe-coverage-ab.json --out-md /tmp/c.md
# 单侧采集（看绝对数字 / HTML）
make test-probe-cov && make test-probe-cov-html   # 后者：HTML → target/coverage-probe/
```
