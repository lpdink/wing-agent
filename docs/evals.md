# wing-mvs 真实任务评测

评测入口是 `scripts/evals/run.py`。它把任务 seed 复制到独立工作区，任务结束后由工作区之外的 verifier 生成结果，并保存每次 repeat 的原始样本。第一阶段只生成维护者审阅材料，不接入合并门禁。

```sh
uv run python scripts/evals/run.py selftest
uv run python scripts/evals/run.py run \
  --model <model-id> \
  --repeats 3 \
  --output target/evals
```

真实任务启动前必须存在 `sandbox-exec`、`bwrap` 或通过 `WING_EVAL_SANDBOX` 指定的隔离后端。缺少后端时 runner 拒绝启动真实任务。self-test 和受控 Provider plumbing smoke 不要求真实模型或隔离后端。runner 把带凭据的 Gateway 配置留在 `runner-private`，在 sandbox 外启动独立 Gateway，Agent 工作区只保存去密后的独立端口配置。每次任务分配独立 Gateway 端口并在 verifier 前停止 Gateway。

每次运行使用五个物理根目录。

- `catalog` 保存公开任务清单
- `seed` 保存复制前的任务种子
- `runner-private` 保存 verifier 和 expected bundle
- `agent-workspace` 保存 Agent 工作区与运行时目录
- `artifacts` 保存 verifier 结果、CLI 输出、usage 和 `run.json`

Agent 只接收 `agent-workspace` 和其中的运行时目录。runner 不把 `runner-private`、expected 文件、verifier 命令或结果路径放进 prompt 或环境变量。verifier 只从标准输入接收 `workspace_root`、`task_id` 和 `run_id`。结果写入 `artifacts`，使用临时文件、fsync 和原子 rename，报告保存结果 hash。工作区内的同名结果文件不会参与判定。

catalog、seed、private bundle、commit、model、tools 和 prompt 都会进入 hash。`repeat-1`、`repeat-2` 和 `repeat-3` 各自保留 `run.json` 与 verifier artifact，Markdown 报告只做可读投影。失败分类使用 `task_failure`、`harness_failure` 和 `budget_exhausted`，Provider 500、Gateway 启动失败和 verifier 环境错误不会计入 Agent 通过率。

八个固定任务覆盖单文件修改、多文件重构、工具失败恢复、长输出处理、上下文续作、工作区边界、版本控制收口和组合工具路径。private verifier 的参考结果不进入 Agent 工作区。任务资产改变后，旧报告只能作为历史结果。

没有 API key 时可以运行 self-test 和 fake Provider smoke。假 Provider 的成功只证明公开 `wing run`、`wing wait`、`wing info`、独立 `WING_HOME`、usage 与 artifact plumbing 可用，不作为真实模型能力分数。
