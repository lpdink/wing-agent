# Go Gateway 隔离试用与回切

Go Gateway 是单机实验候选。默认安装和启动仍使用 Python，`make gateway` 仍运行 Python 网关。试用时显式指定 Go 可执行文件，继续使用现有 `wing` 客户端。下面在 Linux 本机的回环地址上，用假 Provider 和合成会话演练 Python → Go → Python。试用目录应放在本地文件系统上，与日常网关、配置、工作区和数据隔离。

已有 `wing` 客户端也可以[直接管理 Go 网关](#用-wing-管理网关)。

## 准备隔离环境

从仓库根目录在一个专用 Bash shell 中依次执行。需要 Go 1.27 或更新版本、`make`、`uv`、Python 3.12 或更新版本、`curl`、`gzip`、`flock` 和当前版本的 `wing` 客户端。

```bash
set -euo pipefail
umask 077
wing_bin=$(command -v wing)
trial=$(mktemp -d "${TMPDIR:-/tmp}/wing-go.XXXXXXXX")
wing_home="$trial/wing"
sessions="$trial/sessions"
mkdir -p "$trial/home" "$trial/tmp" "$trial/workspace" "$wing_home/core" "$sessions"

make build-go GO_OUT="$trial/bin"
go_gateway="$trial/bin/wing-gateway"
UV_PROJECT_ENVIRONMENT="$trial/venv" uv sync --locked --no-install-project --no-install-package wing-cli
py_gateway="$trial/venv/bin/wing-gateway"
python="$trial/venv/bin/python"

# 只传入试用环境。客户端在网关未就绪时会因找不到指定的启动程序而停止。
trial_env=(env -i "PATH=$PATH" "HOME=$trial/home" "WING_HOME=$wing_home"
  "WING_SESSIONS_PATH=$sessions" "TMPDIR=$trial/tmp" "NO_PROXY=127.0.0.1,localhost"
  "WING_GATEWAY_CMD=$trial/disable-autostart" PYTHONDONTWRITEBYTECODE=1)
```

`env -i` 清除继承的编排身份（例如 `WING_SESSION_ID`、`WING_WORKSPACE`、`WING_MODEL_NAME`）、凭据和代理设置。这里的 `WING_GATEWAY_CMD` 专用于阻止客户端意外自启。在允许自启的隔离环境中，该变量可指向 Go 的绝对可执行路径，供原有 `wing start` 在端点空闲时选用。已在监听的网关会被复用，因此更改该变量后仍须先完成停机交接。

## 启动假 Provider 和自检

下面复用仓库的假 Provider。它只监听 `127.0.0.1`，使用本机分配的端口，按顺序返回三段固定文本。生成的 `$WING_HOME/core/config.yaml` 使用另一个回环端口，关闭 Fleet 和 Hook，默认模板的工具集为空。到回切结束前保留假 Provider 进程，以便配置中的地址在各阶段一致。

```bash
cat > "$trial/provider.py" <<'PY'
import asyncio
import os
import signal
from pathlib import Path

from wing_probe.env import render_config_yaml, reserve_port
from wing_probe.provider.script import Script, Turn
from wing_probe.provider.server import FakeProvider


async def main():
    provider = FakeProvider()
    provider.register("trial", Script(*[
        Turn.of(text=text, chunk=3)
        for text in ("Python 基线 OK", "Go 试用 OK", "Python 回切 OK")
    ]))
    stop = asyncio.Event()
    asyncio.get_running_loop().add_signal_handler(signal.SIGTERM, stop.set)
    async with provider:
        port = reserve_port()
        config = Path(os.environ["WING_HOME"]) / "core" / "config.yaml"
        config.write_text(render_config_yaml(
            provider_base_url=provider.base_url, gateway_port=port,
            model="trial", tools=(),
        ) + "fleet:\n  enabled: false\nmemory:\n  index_history: true\n", encoding="utf-8")
        print(port, flush=True)
        await stop.wait()


asyncio.run(main())
PY

cleanup() {
  local pid
  for pid in "${gateway_pid:-}" "${provider_pid:-}"; do
    if [[ -n "$pid" ]]; then
      kill -TERM "$pid" 2>/dev/null || true
      wait "$pid" || true
    fi
  done
}
trap cleanup EXIT
"${trial_env[@]}" "$python" "$trial/provider.py" > "$trial/port" &
provider_pid=$!
for ((attempt = 0; attempt < 50; attempt++)); do
  [[ ! -s "$trial/port" ]] || break
  kill -0 "$provider_pid"
  sleep 0.1
done
read -r port < "$trial/port"
base="http://127.0.0.1:$port"

wing_trial() { (cd "$trial/workspace" && "${trial_env[@]}" "$wing_bin" "$@"); }

start_gateway() {
  (cd "$trial/workspace" && exec "${trial_env[@]}" "$1" --host 127.0.0.1 --port "$port") \
    > "$trial/$2.log" 2>&1 &
  gateway_pid=$!
  curl --noproxy '*' -fsS --retry 15 --retry-connrefused --retry-delay 1 \
    --max-time 3 "$base/api/health"
  curl --noproxy '*' -fsS "$base/api/settings/get" > "$trial/settings.json"
  "$python" - "$trial/settings.json" "$wing_home/core/config.yaml" <<'PY'
import json
import sys
from pathlib import Path

settings = json.loads(Path(sys.argv[1]).read_text())
if settings["config_path"] != sys.argv[2] or settings["setup_mode"] or settings["problems"]:
    sys.exit("试用端口未连到预期配置，或网关配置存在问题")
PY
  kill -0 "$gateway_pid"
  printf '\n网关 PID %s，日志 %s\n' "$gateway_pid" "$trial/$2.log"
}

stop_gateway() {
  kill -TERM "$gateway_pid"
  local status=0
  wait "$gateway_pid" || status=$?
  gateway_pid=
  [[ "$status" == 0 || "$status" == 143 ]]
  flock -n "$wing_home/core/gateway.lock" flock -n "$sessions/.gateway.lock" true
}
```

每次启动应看到健康回执，并通过配置路径与运行模式的自检。预选端口在真正监听前有被占用的窗口。遇到身份不符、端口占用或配置错误，先查看该次启动日志，再用新的试用目录重做。客户端和网关使用同一份配置里的端口，避免客户端回到日常网关。

## 停写冷备和回切

每次换后端前，先停止提交新请求，让已接收的回合结束，关闭连接到该试用端口的客户端并暂停其他写入来源。然后调用 `stop_gateway` 正常停机。它发送 `SIGTERM`，等待原进程退出，并检查本演练的两把锁都已释放。锁文件会留在磁盘上，即使端口已关闭，原进程也可能仍在收尾。若停机报错、被强杀或锁仍被持有，先排查日志和写入进程，再决定从哪份已确认的冷备启动。

两个网关使用同一个 `WING_HOME` 时，共用 `$WING_HOME/core/gateway.lock`。双方都把同一个会话目录作为外置根时，共用该目录下的 `.gateway.lock`。在这两种布局中，启动时遇到对方持有的共同锁会退出 `75`。

如果一个网关使用自己的默认会话目录 `$WING_HOME/core/sessions`，另一个网关使用不同的 `WING_HOME`，却把 `WING_SESSIONS_PATH` 指到前者的默认目录，两边会持有不同的锁。在不同端口监听的两个网关可能同时写入同一份会话数据。遇到这种布局，先停写并核对原网关进程确已退出，再复制数据或启动接任网关。环境变量只指定数据目录，数据复制须在停写后手动完成。整个过程保持单写者，并且只在合成数据副本上演练回切。

1. **建立 Python 基线。** 在合成工作区创建一轮会话和一条显式记忆。假 Provider 应返回 `Python 基线 OK`。等历史索引收录会话后，归档会话并停机。

   ```bash
   sid=go-trial
   start_gateway "$py_gateway" python-before
   wing_trial -p '合成基线' --session-id "$sid"
   curl --noproxy '*' -fsS -H 'Content-Type: application/json' \
     --data '{"summary":"合成冷备记忆","content":"来自 Python 基线。"}' "$base/api/memory"
   for ((attempt = 0; attempt < 20; attempt++)); do
     wing_trial memory list --source trace --session-id "$sid" --json > "$trial/trace.json"
     if "$python" -c 'import json, sys; sys.exit(not json.load(sys.stdin)["items"])' < "$trial/trace.json"; then
       break
     fi
     sleep 1
   done
   [[ "$attempt" -lt 20 ]]
   wing_trial archive "$sid"
   stop_gateway
   ```

2. **保存试用前原件。** 在停写后把合成归档历史压成 gzip，模拟冷存储。随后全量复制两个数据根，保留隐藏文件、相对符号链接和权限。若另有外置文件或链接，其目标也须是已停写、纳入备份的合成数据。保留 `$WING_HOME` 整体，包括配置及备份、`core/wing.db`、`core/memory/` 中的数据库、FTS 索引和历史索引游标。复制存在的 SQLite `-wal` 和 `-shm`，与各自主库一起保存。会话根须包含历史、元数据、附件、媒体、归档索引及压缩历史。停机后 WAL 和 SHM 可能已消失。把这份原件留在 `pre-go`，后续网关只打开外面的工作副本。

   ```bash
   history="$sessions/.archive/$sid/history.jsonl"
   if [[ -f "$history" && ! -f "$history.gz" ]]; then gzip -n -- "$history"; fi
   gzip -t -- "$history.gz"
   mkdir "$trial/pre-go"
   cp -a -- "$wing_home" "$sessions" "$trial/pre-go/"
   diff -qr --no-dereference "$wing_home" "$trial/pre-go/wing"
   diff -qr --no-dereference "$sessions" "$trial/pre-go/sessions"
   ```

3. **显式试用 Go。** 从相同工作目录打开工作副本，核对归档列表和显式记忆，恢复 gzip 归档并追加一轮。应看到 `Go 试用 OK`。再新增一条合成记忆，然后停写并等待 Go 退出。

   ```bash
   start_gateway "$go_gateway" go
   wing_trial archive --list --json
   wing_trial memory list --source explicit --json
   wing_trial archive --restore "$sid"
   wing_trial -p '合成 Go 写入' -r "$sid"
   curl --noproxy '*' -fsS -H 'Content-Type: application/json' \
     --data '{"summary":"Go 合成记忆","content":"来自 Go 试用。"}' "$base/api/memory"
   stop_gateway
   ```

4. **选择 Python 回切路径。** 两条路径可以依次演练。要尝试保留 Go 期间的写入，先为停写后的工作副本再做一份冷备，再用同一套 Python 网关打开当前工作副本。核对历史包含两端的回合，记忆列表包含两条显式记忆，历史索引能读出原会话的轨迹。追加一轮后应收到 `Python 回切 OK`。发现库打不开、历史或归档缺失、索引异常时，先停机并保留现场，再使用试用前原件。

   ```bash
   mkdir "$trial/post-go"
   cp -a -- "$wing_home" "$sessions" "$trial/post-go/"
   start_gateway "$py_gateway" python-after
   wing_trial tail "$sid" --json
   wing_trial memory list --source explicit --json
   wing_trial memory list --source trace --session-id "$sid" --json
   wing_trial -p '合成 Python 回切写入' -r "$sid"
   stop_gateway
   ```

   要回到试用前状态，确保网关已退出，把当前两个数据根整体移走，再从 `pre-go` 复制到原绝对路径。启动 Python 后，此会话应仍在归档列表中，显式记忆只有 Python 基线创建的一条。复制或移动失败时，先核对两个数据根均来自同一份快照，再启动网关。

   ```bash
   mkdir "$trial/after-trial"
   mv -- "$wing_home" "$sessions" "$trial/after-trial/"
   cp -a -- "$trial/pre-go/wing" "$trial/pre-go/sessions" "$trial/"
   start_gateway "$py_gateway" python-restored
   wing_trial archive --list --json
   wing_trial memory list --source explicit --json
   stop_gateway
   ```

   从 `pre-go` 恢复只带回冷备时已有的数据。此后产生的历史、配置改动、记忆、用量和归档变化留在移走的副本中。网关不会自动合并两个目录里的改动。直接用 Python 打开 Go 写过的副本时，按实际历史、归档、记忆及索引结果判断该副本是否可继续使用。

## 用 `wing` 管理网关

在上面的演练中，`wing_trial` 禁用了自启。完成停写、冷备和回切，确认原进程退出且两把锁已释放后，可在同一试用目录验证 CLI 接管。下面的 Linux 示例需要 `unshare`、`ip` 和非特权用户命名空间支持。整个代码块一次执行，若隔离失败就停止。它只在新网络命名空间中启用回环，端口交接期间不会复用宿主上的其他网关。假 Provider 在外层，这一步只查状态和会话列表，不提交新回合。

```bash
"${trial_env[@]}" unshare --map-current-user --keep-caps --net --pid --mount-proc \
  --fork --kill-child bash -euo pipefail -s -- \
  "$wing_bin" "$go_gateway" "$py_gateway" "$python" "$port" "$trial" <<'CLI'
ip link set lo up
cd "$6/workspace"
config="$WING_HOME/core/config.yaml"
"$4" - "$config" "$5" <<'PY'
import sys
from pathlib import Path
import yaml

gateway = yaml.safe_load(Path(sys.argv[1]).read_text())["gateway"]
port = int(sys.argv[2])
if not 0 < port < 65536 or port == 32523 or (gateway["host"], gateway["port"]) != ("127.0.0.1", port):
    sys.exit("配置与试用端口不符")
PY
cp -- "$config" "$6/cli-config.yaml"
wing_bin=$1
go_gateway=$2
py_gateway=$3
trial=$6
wing_auto() {
  cmp -s "$config" "$trial/cli-config.yaml" || return 1
  WING_GATEWAY_CMD="$1" "$wing_bin" "${@:2}"
}
wait_for_locks() {
  flock -w 10 "$WING_HOME/core/gateway.lock" flock -w 10 "$WING_SESSIONS_PATH/.gateway.lock" true
}
trap 'wing_auto "$go_gateway" stop >/dev/null || true; wait_for_locks' EXIT
wing_auto "$go_gateway" start
wing_auto "$go_gateway" status
wing_auto "$go_gateway" restart --json
wing_auto "$go_gateway" stop
wing_auto "$go_gateway" stop
# 端点空闲时，ps 会自行启动所选网关。启动提示写到 stderr。
wing_auto "$go_gateway" ps --all --json
wing_auto "$go_gateway" stop
wait_for_locks
wing_auto "$py_gateway" start
wing_auto "$py_gateway" status
wing_auto "$py_gateway" stop
wait_for_locks
trap - EXIT
CLI
```

发生错误时，退出钩子先尝试正常停机。隔离 shell 退出时，内核会清理该 PID 命名空间内的剩余进程。若演练被中断，先核实锁已释放并检查日志，再决定是否继续使用工作副本。

`wing` 从 `$WING_HOME/core/config.yaml` 读取 `gateway.host` 和 `gateway.port`，用 `-H`、`-p` 启动同名 `wing-gateway`。请先核对配置可读且端口正确，缺失或解析失败时 CLI 会使用默认端点。`start` 和 `restart` 的 `--host`、`--port` 只影响本次命令，`status`、`stop` 和后续自启仍读文件。

`wing restart --json` 在同一端点先停后启。JSON 回执含 `ok`、`host`、`port` 和 `stop` 四个字段。检查退出码和回执，核对 stderr 中的新 PID，再单独运行 `wing status` 确认网关就绪。`stop` 按端点不可达判断停机，旧进程可能仍在收尾。换后端前仍须按上文确认原进程退出并完成冷备。

`wing start`、`restart` 的启动阶段和命令自启共用同一套 5 秒等待预算，涵盖首次探活、端口检查、锁冲突退避和后续就绪检查。只有子进程已退出且退出码为 75 时才重试，最多重试 6 次（含首次共 7 次），每次都沿用原截止时间。`restart` 的停机阶段单独计时。若到期时新进程仍存活但未就绪，显式启动会在 stderr 提醒，自启命令会报错退出。进程可能继续启动，可查看 `$WING_HOME/core/logs/gateway.log` 并用 `wing status` 复查。

在已隔离好 `HOME`、`WING_HOME` 和 `WING_SESSIONS_PATH` 的普通 shell 中，按以下方式选择下一次启动的程序。端点上已有健康网关时，`start` 和自动启动命令会复用它。`status` 和 `stop` 不自启。

- **临时切换**用 `WING_GATEWAY_CMD="$go_gateway" wing start`。单次赋值不影响下一条命令，重启或自启时需要再次指定。该变量接受可执行文件路径，建议用绝对路径，不能附带参数。指定无效路径会报错。
- **持久选择**可在专用试用环境的启动脚本里 `export WING_GATEWAY_CMD=/绝对路径/wing-gateway`，指向保留在固定位置的 Go 二进制。未设置时先查 `$WING_HOME/venv/bin/wing-gateway`，再按 `PATH` 顺序查找同名可执行文件。因此只要没有前两项覆盖，`PATH` 中原有位置的同名链接指向 Go 就能生效。无需替换默认安装。
- **回切 Python** 时，完成停写和备份后，从启动脚本移除覆盖并 `unset WING_GATEWAY_CMD`，确认 venv 或 `PATH` 中首先命中的程序已恢复为 Python。若同名链接仍指向 Go，可显式 `export WING_GATEWAY_CMD="$py_gateway"` 后再 `wing start`。新旧进程务必使用预期的数据根。

`wing --version` 显示客户端构建。`wing status` 的 `Version` 和 `Commit` 来自运行中网关的 `/api/health`。`wing start` 复用已有网关时也原样显示该版本字符串，保留网关提供的 `v` 前缀。`make build-go` 默认注入 `git describe --tags --always` 和提交前 7 位；直接 `go build` 可从 VCS 元数据取前 7 位，缺版本时显示 `dev`。双方提交都可用且不同时，`status` 在 stderr 提醒构建差异，退出仍成功。缺失提交显示 `unknown`。版本字符串不能单独证明后端类型。在 Linux 的同一 PID 命名空间内，可用 `readlink /proc/<新PID>/exe` 检查实际程序。

演练完成后停止假 Provider。日志、工作副本和冷备都留在 `$trial`，供核对。

```bash
kill -TERM "$provider_pid"
wait "$provider_pid"
provider_pid=
printf '%s\n' "$trial"
```

## Python 用户 Hook 例外

Go 识别 `hooks` 配置并对匹配的 Python 文件给出诊断，但不会导入 `.py` 模块或执行处理器。运行时重载也不会激活这些注册。受影响的行为包括：

- `before_session_start` 在 Python 新建或 fork 会话时可修改会话元数据和追加系统提示词，并产生初始化副作用。依赖这些修改的首条消息或新会话在 Go 上缺少相应注入。
- `before_user_message` 可改写用户输入，异步处理器也可在输入落盘前等待。依赖处理器做输入脱敏、补充上下文或等待信号的流程会失去这些行为。
- `before_tool_call` 可改写工具参数，`after_tool_call` 可改写回灌给模型的工具结果文本。依赖 Hook 约束参数或脱敏输出的工作流应继续使用 Python。
- 任何依赖 Python 模块导入副作用的流程，例如装载用户扩展、设置测试门闩或注入文件操作故障，都需要 Python 执行。

这套自检只覆盖合成环境里的启动、回合、停机和回切。长期稳定性、容量和用户数据的双向可写兼容性需要独立验收。试用期间保留 Python 原件与对应版本。

## 工程验证

从仓库根目录按 [开发环境](../AGENTS.md#开发) 准备工具和本树 `.venv`。`develop-v2` 的 CI 接入 `Python Check`、`Rust Check`、`Probe Check`、`Go Check` 和 `Go Probe Check`，PR 另跑 `Check PR title`。

`Go Check` 准备依赖后，通过 `make check-go` 执行 gofmt、`go -C gateway mod tidy -diff`（检查 `go.mod` 和 `go.sum` 漂移）、`go mod verify`、vet 和 staticcheck，再跑带覆盖率的单测和 race。单项复跑用 `make check-go`、`make test-go`、`make test-go-race`，单测可传 `GO_TEST_PACKAGES` 和 `GO_TEST_ARGS` 定位。

### Linux Go 增量覆盖率

PR 以目标分支与检出提交的 merge-base 为基准，按新增侧可执行行合计，门槛为 90%。Linux 构建纳入的 Go 生产文件中，改动行的源代码与 Go profile 中正语句数的区块相交才计入分母，同一行的相关区块须全部命中才算覆盖。`_test.go`、Linux 构建之外的文件、空白、独立注释、仅含花括号的行和无插桩的初始化表达式不计入。纯删除和仅改名不产生新增行。有效 profile 下没有可执行改动行时通过，百分比留空。缺失、无效、无法映射的 profile 或改动文件缺失应有区块均判失败。

在 Linux 上提交改动后，保持检出版本、Go 工具链、架构、CGO 和构建标记一致，再用全量包复跑。`PATCH_BASE` 默认 `origin/develop-v2`。`develop-v2` PR 的 CI 对事件合并提交运行门禁，`PATCH_BASE` 固定为事件的目标提交 SHA。

```bash
make test-go-cov GO_TEST_ARGS=-count=1
make patch-cov-go
```

默认报告为 `target/go/coverage-go.out` 和 `target/go/patch-go.json`，可给两条命令传同一个 `GO_OUT`。CI 分别归档为 `go-coverage` 和 `go-patch`。`develop-v2` PR 的主覆盖率评论包含 Go 单测总量的 merge-base 对比、Go 增量门禁与 Rust 覆盖率。

单测总量的基线是 PR head 与事件目标提交的 merge-base。`gateway/` 无变化时复用本轮总量。仅 `gateway/README.md` 变化且模块根包没有 `go:embed` 指令时也可复用。其他网关改动均运行基线单测，包括测试、模块依赖、嵌入资源和测试数据。基线不可用时仍显示本轮有效数字。

### 两后端 probe

- 两个门禁都使用本树 `target/debug/wing`，以 `WING_GATEWAY_BIN` 指定网关。`make test-probe` 固定用本树 `.venv/bin/wing-gateway` 跑完整 Python 套件，包含 Python 专属场景。
- `make test-probe-go GO_PROBE_STRICT=1` 构建并选用 Go 网关（默认 `target/go/wing-gateway`），先跑 runner 自检，再跑全部适用节点。按 [`go-probe-python-nodes.txt`](../scripts/ci/go-probe-python-nodes.txt) 精确排除依赖 Python Hook 或运行时的节点。新增例外须说明绑定原因和替代覆盖。
- CI 保持 `GO_PROBE_STRICT=1` 并跑完整 Go 分区。严格模式要求每个预期节点执行且通过一次，跳过数必须为零。任何跳过都使门禁失败，禁止靠跳过场景放行。用执行报告定位失败、跳过、缺失、重复或多跑的节点。直接运行时报告默认在 `target/go/probe-go-execution.json`，CI 以 `go-probe-execution` 归档。仅在本地筛选或收集时可用 `GO_PROBE_STRICT=0`，筛选参数用 `GO_PROBE_ARGS`。`make test-probe-go-full` 含 Python 专属节点，供诊断。

### 报告与发布

- `Perf Gateway` 使用 Python 网关，归档 `perf-gateway` 含 `perf-gateway.json`、`perf-gateway.md` 和原始数据。
- `Probe Coverage` 按 PR 目标分流。`develop` 在原有路径范围内跑 Python probe。本地 `make test-probe-cov` 写 `coverage-probe.json`，`make test-probe-cov-html` 另写 `target/coverage-probe/`。`develop-v2` 的非 draft PR 用实际 Go 网关跑严格 probe，基线取事件 `base.sha` 与 `head.sha` 的 merge-base。同一提交复用一次采集。两侧分别跑各自的场景集，并验证进程覆盖率完整落盘。Go 采集工具单独检出 `github.workflow_sha`。在 PR 事件下，工作流版本可能包含该 PR 对采集脚本的修改。
- Go 集成覆盖率按已插桩的可执行代码行汇总。报告列出总量与差值、改动行命中和逐行新增未覆盖、覆盖掉落及新增覆盖，改名与移动行号按 Git diff 对齐。改动的未测文件另外点名。`probe-coverage-ab` 归档包含比较 JSON 和两侧 profile、严格执行报告及采集日志。Fork PR 的报告在 `probe-coverage-comment` 归档和运行摘要中查看，依赖安装使用本轮 runner 的本地缓存。同仓评论发布前核对 PR 当前目标分支、head 和状态。集成报告独立于单测门禁。
- Go 单测与集成报告保留总量差值，变化小于 0.2 个百分点时提示可能存在测量噪声。集成报告对 1 至 15 行的逐行变化也提示可能存在时序噪声。提示不改变统计、行号或门禁。
- PR 只有在 `gateway/` 下的 Go 生产文件有变动时才跑基准冒烟（排除 `_test.go`）。`Go Check` 执行 `go -C gateway test -mod=readonly -run '^$' -bench . -benchmem -benchtime=1x -count=1 ./...`。命令成功时允许零样本，执行失败会使检查失败。冒烟无性能阈值。运行后将 `target/go/bench-go.txt` 和 `target/go/bench-go-meta.txt` 归档为 `go-benchmark-<检出提交 SHA>`，保留 30 天，失败时也尝试上传。
- 本地完整基准用 `make bench-go`（需要 `shasum`），无样本时命令失败。`GO_TEST_PACKAGES`、`GO_BENCH`、`GO_BENCH_COUNT` 默认分别为 `./...`、`.`、`5`。含子基准锚点的正则用单引号括起，例如 `make bench-go GO_BENCH='^BenchmarkExample$/^Small$'`，将示例名称换成实际名称。前后对比使用同一机器、工具链、包、筛选、重复次数和并发设置，为两侧分别指定绝对 `GO_OUT`，保留 `bench-go.txt` 和 `bench-go-meta.txt`（默认目录为 `target/go/`）。
- 默认分支仍需同步 [`wing-review.yml`](../.github/workflows/wing-review.yml) 的 `pull_request_target` 筛选，使自动审查覆盖 `develop-v2`。
- `develop-v2` 仅供维护验证。禁止给该分支的提交打 `v*` 发布标签，也禁止选该分支手动运行发布。现有 [发布工作流](../.github/workflows/publish.yml) 仍接受标签和手动触发，发布限制由团队执行。
