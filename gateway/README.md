# Go Gateway 隔离试用与回切

Go Gateway 是单机实验候选。默认安装和启动仍使用 Python，`make gateway` 仍运行 Python 网关。试用时显式指定 Go 可执行文件，继续使用现有 `wing` 客户端。下面在 Linux 本机的回环地址上，用假 Provider 和合成会话演练 Python → Go → Python。试用目录应放在本地文件系统上，与日常网关、配置、工作区和数据隔离。

## 准备隔离环境

从仓库根目录在一个专用 Bash shell 中依次执行。需要 Go 1.26 或更新版本、`make`、`uv`、Python 3.12 或更新版本、`curl`、`gzip`、`flock` 和当前版本的 `wing` 客户端。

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
