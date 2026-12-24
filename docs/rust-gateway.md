# 在隔离副本试用 Rust 网关

本文使用 Linux 和 Bash。试验机需有 `git`、`cargo`、`python3`、`curl`、`ss` 及 GNU 文件工具。保留已安装的原版 `wing` 及同版 Python 网关。在独立试验机或虚拟机上切换网关，使用可丢弃的会话和工作区。试验机应无法访问原始数据、宿主共享目录、生产服务或凭据。只允许访问专用测试模型端点，能在本机回环运行的测试端点可完全断开外网。

Python 用户 Hook 是这次替换唯一有意放弃的能力。Rust 不加载或执行它们，也不会为此发出告警。若 Hook 负责注入内容、准入校验、审计或清理，依赖它的工作继续使用 Python。本文验证的是一次写入、会话续聊、重启和回退流程。其他能力和数据格式要单独验证。

## 1. 拉取并锁定源码

在新的 Bash 中执行。把 `EXPECTED_SHA` 换成你要验证的完整提交 SHA。分支会移动，先核对实际拉取的提交。`test` 或其他命令失败时当前 Bash 会退出，保留工作目录并查明原因，再从已确认的步骤继续。

```bash
set -euo pipefail
umask 077
EXPECTED_SHA='替换为要验证的完整提交 SHA'
BUILD_ROOT=$(mktemp -d)
cd "$BUILD_ROOT"
git init
git fetch --no-tags https://github.com/lpdink/wing-agent.git refs/heads/feature/rust-gateway
ACTUAL_SHA=$(git rev-parse --verify 'FETCH_HEAD^{commit}')
printf '%s\n' "$ACTUAL_SHA"
test "$ACTUAL_SHA" = "$EXPECTED_SHA"
git switch --detach "$ACTUAL_SHA"
test "$(git rev-parse HEAD)" = "$EXPECTED_SHA"
cargo build --locked --release --bin wing-gateway
RUST_GATEWAY=$(realpath -e "${CARGO_TARGET_DIR:-target}/release/wing-gateway")
file "$RUST_GATEWAY"
sha256sum "$RUST_GATEWAY"
"$RUST_GATEWAY" --help
```

记下完整 SHA、ELF 的绝对路径和 SHA-256。把二进制放到试验机的独立位置，复制后再核对摘要。保留原 `wing` 和原 Python 安装目录，尤其是 Python launcher 的虚拟环境及解释器。Rust 命令行可用 `--help`，运行版本从健康接口核对。有的构建健康响应只给出 `dev` 或 `commit: null`，源码归属依靠构建时锁定的 SHA 与实际运行映像的摘要。

## 2. 停写、备份、审查试验副本

**执行第 2–4 节前先确认来源。** 只接受由原 Python 网关留下且从未经 Rust 写入的停机冷备，或全新合成的空数据根。先查备份来源和实际使用记录；仅有新 `ROOT`、缺少 `rust-used` 标记或目录看起来正常，均不能证明安全。

若数据已交给 Rust、可能含未决记录，或来源说不清，停止本节。复制、改名和换 `ROOT` 都不能让它进入初始化。按第 5 节在实际原配对下停写、保全完整现场，用同版 `--check-cutback` 核对退出码及两根回执；需要恢复则让 Rust 结清后重检，或还原已核验的完整备份。即使检查通过，也走回切流程。

1. 先在原环境结束正在执行的轮次，关闭客户端及自动启动任务，用原管理方式停止原网关。根据原环境实际端口确认监听已消失、对应进程已退出。停止对同一目录写入的其他工具。确认停写前不要复制。`wing stop` 返回或健康检查失败时，仍要等进程退出。
2. 确认原进程实际使用的目录。`${WING_HOME:-$HOME/.wing}` 下含 `core/config.yaml`、`core/wing.db`、其他数据库和客户端配置。会话根默认是其 `core/sessions`，也可能由 `WING_SESSIONS_PATH` 指到外部。保留整个会话根（含 `.archive`、元数据、历史、外部化内容和附件）与工作区；数据库与同目录存在的 `-wal`、`-shm`、`-journal` 一起复制。检查并另存所有外置资源。先查明符号链接、挂载点和外部依赖；以下命令用于一个已审计、无嵌套挂载的工作区，以及默认或位于 Wing 根之外的会话目录。
3. 在停写窗口制作私有离线备份。确认来源后，将 `SOURCE_KIND` 填为 `python-only-cold`（仅 Python 写过的停机数据）或 `new-synthetic`（全新合成空根，例如只含试验配置）。以下三个源路径换成已核实的绝对路径。备份目录放在源树之外的私有卷，并保留源路径与备份的对应关系。副本可能含历史、密钥和内网地址，按敏感数据保管。

```bash
set -euo pipefail
umask 077
SOURCE_KIND=''
case "$SOURCE_KIND" in
  python-only-cold|new-synthetic) ;;
  *) echo '未确认来源，停止备份初始化并按第 5 节处理' >&2; exit 1 ;;
esac
SRC_WING=$(realpath -e '/原始/Wing根')
SRC_SESSIONS=$(realpath -e '/原始/会话根')
SRC_WORK=$(realpath -e '/原始/工作区')
BACKUP_PARENT=$(realpath -e '/私有备份卷')
for SOURCE in "$SRC_WING" "$SRC_SESSIONS" "$SRC_WORK"; do
  case "$BACKUP_PARENT/" in "$SOURCE/"*) echo '备份卷必须在源树之外' >&2; exit 1 ;; esac
done
BACKUP=$(mktemp -d "$BACKUP_PARENT/wing-backup.XXXXXXXX")
case "$SRC_SESSIONS" in
  "$SRC_WING/core/sessions") SESSIONS_REL=wing/core/sessions ;;
  "$SRC_WING"|"$SRC_WING/"*) echo '先为非默认嵌套会话根核对备份布局' >&2; exit 1 ;;
  *) SESSIONS_REL=sessions ;;
esac
cp -a -- "$SRC_WING" "$BACKUP/wing"
if [ "$SESSIONS_REL" = sessions ]; then
  cp -a -- "$SRC_SESSIONS" "$BACKUP/sessions"
fi
cp -a -- "$SRC_WORK" "$BACKUP/workspace"
printf '%s\n' "$SESSIONS_REL" > "$BACKUP/sessions-relative"
diff -qr --no-dereference -- "$SRC_WING" "$BACKUP/wing"
diff -qr --no-dereference -- "$SRC_SESSIONS" "$BACKUP/$SESSIONS_REL"
diff -qr --no-dereference -- "$SRC_WORK" "$BACKUP/workspace"
printf '%s\n' "$SOURCE_KIND" > "$BACKUP/source-kind"
tar --sort=name --format=gnu --numeric-owner -C "$BACKUP" -cf - . | sha256sum > "$BACKUP.sha256"
printf '%s\n' "$BACKUP" "$BACKUP.sha256"
```

离线保管原始备份及外置摘要。复核被导入的副本确实满足本节开头的来源要求，再填 `IMPORT_KIND`。摘要只验证副本与备份一致，`source-kind` 只记录备份时确认的来源。将备份及对应的 `.sha256` 副本放在试验机同一目录；下例填写备份目录的绝对路径。`ROOT` 是私有试验目录，留存结果时请避开会自动清理的临时卷。
```bash
set -euo pipefail
umask 077
IMPORT_KIND=''
case "$IMPORT_KIND" in
  python-only-cold|new-synthetic) ;;
  *) echo '未确认来源，停止导入并按第 5 节处理' >&2; exit 1 ;;
esac
BACKUP=$(realpath -e '/试验机/导入的备份')
test "$IMPORT_KIND" = "$(cat -- "$BACKUP/source-kind")"
tar --sort=name --format=gnu --numeric-owner -C "$BACKUP" -cf - . | sha256sum -c "$BACKUP.sha256"
ROOT=$(mktemp -d)
TRIAL=$ROOT/trial
cp -a -- "$BACKUP" "$TRIAL"
tar --sort=name --format=gnu --numeric-owner -C "$TRIAL" -cf - . | sha256sum -c "$BACKUP.sha256"
printf '%s\n' "$IMPORT_KIND" > "$ROOT/source-kind"
SESSIONS_REL=$(cat -- "$TRIAL/sessions-relative")
case "$SESSIONS_REL" in
  wing/core/sessions)
    test ! -e "$TRIAL/sessions"
    test ! -L "$TRIAL/sessions"
    mv -T -- "$TRIAL/$SESSIONS_REL" "$TRIAL/sessions"
    ;;
  sessions) ;;
  *) exit 1 ;;
esac
printf '%s\n' sessions > "$TRIAL/sessions-relative"
printf '%s\n' sessions > "$ROOT/sessions-relative"
printf 'ROOT=%s\nTRIAL=%s\n' "$ROOT" "$TRIAL"
```

试验统一使用独立会话根。来源若采用默认布局，复制后将在副本内移动整个会话根。旧备份仍保持原布局。在试验机上检查并调整 **`TRIAL` 中的副本**，完成后才启动网关。

- 若副本带有 `wing/venv`，离线移出试验树，使用试验机独立安装的原版 Python launcher。Python 生成的 `wing/core/logs/new.log` 若为符号链接，下面会把它移到试验树外。检查链接、硬链接来源、挂载点、Git worktree 指针和工具配置。绝对或相对引用都须落在已审计的试验数据、独立安装或系统目录。示例拒绝留下任何符号链接和特殊文件。
- 核对目标会话 `metadata.json` 保存的 `workspace` 与其他路径，将要使用的工作区映射到 `$TRIAL/workspace`。核对历史、附件、压缩归档、模板、技能、规则、命令及其他可执行文件或路径。路径可能藏在持久化数据中，单改 `WING_HOME` 或 `cd` 无法改写它们。无法安全审计和映射的会话改用全新合成会话演练。
- 检查 `wing/core/config.yaml` 与复制的客户端配置。设置 `gateway.host: 127.0.0.1`，设置 `gateway.port` 为本次独占的空闲端口，例子用 `42523`。保留所测会话需要的模板和模型标识，把 Provider 地址、凭据换成专用测试值。移除生产代理、Fleet/远程工具配置、自动任务和持久化的待执行操作。只使用可控的测试工具和本地试验文件。Python 首次校验时也可能执行已配置 Hook，先移除试验副本里的 Hook。保留原始备份，不要公开配置、历史或日志。

## 3. 在原版 Wing 上冷启并核对网关

以下命令均在试验机运行。记下第 2 节输出的 `ROOT`。填写试验机上的三个可执行文件绝对路径、已记录的 Rust ELF 摘要和配置中的端口。Python 示例使用安装产生的带绝对 shebang 的 launcher。

```bash
set -euo pipefail
umask 077
# 若当前 shell 已没有 ROOT，先运行 ROOT='/试验机/第2节记录的ROOT'。
ROOT=$(realpath -e "${ROOT:?填入原试验 ROOT}")
TRIAL=$ROOT/trial
SESSIONS_REL=$(cat -- "$ROOT/sessions-relative")
test "$SESSIONS_REL" = sessions
WING=$(realpath -e '/试验机/原版/wing')
PY_GATEWAY=$(realpath -e '/试验机/原版环境/bin/wing-gateway')
RUST_GATEWAY=$(realpath -e '/试验机/候选/wing-gateway')
RUST_SHA256='替换为构建所得的 ELF 摘要'
PORT=42523
if [ ! -d "$ROOT/evidence" ]; then
  if [ -L "$TRIAL/wing/core/logs/new.log" ]; then
    mv -T -- "$TRIAL/wing/core/logs/new.log" "$ROOT/archived-log-link"
  fi
  find -P "$TRIAL" ! -type f ! -type d -print > "$ROOT/unsafe-paths"
  test ! -s "$ROOT/unsafe-paths" || { cat "$ROOT/unsafe-paths" >&2; exit 1; }
fi
mkdir -p -- "$ROOT/home" "$ROOT/tmp" "$ROOT/evidence"
env -i PATH=/usr/bin:/bin HOME="$ROOT/home" TMPDIR="$ROOT/tmp" \
  WING_HOME="$TRIAL/wing" WING_SESSIONS_PATH="$TRIAL/$SESSIONS_REL" \
  ROOT="$ROOT" TRIAL="$TRIAL" PORT="$PORT" WING="$WING" PY_GATEWAY="$PY_GATEWAY" \
  RUST_GATEWAY="$RUST_GATEWAY" RUST_SHA256="$RUST_SHA256" \
  bash --noprofile --norc
```

在这个干净 shell 中运行余下命令。`ss` 必须能够看到本用户的网关 PID。监听检查包括同端口的其他地址和通配地址。健康回执及 `wing status` 用来核对版本和端点，进程映像用来确认运行的是哪个网关。

```bash
set -euo pipefail
umask 077
export LC_ALL=C
URL="http://127.0.0.1:$PORT"
EVIDENCE=$ROOT/evidence
cd "$ROOT"
if [ -d "$TRIAL/workspace" ]; then cd "$TRIAL/workspace"; fi
"$WING" --version
"$PY_GATEWAY" --help
file "$RUST_GATEWAY"
printf '%s  %s\n' "$RUST_SHA256" "$RUST_GATEWAY" | sha256sum -c -

require_free() {
  local rows
  rows=$(ss -H -ltn "sport = :$PORT") || return 1
  if [ -n "$rows" ]; then
    printf '端口已被占用，停止切换\n%s\n' "$rows" >&2
    return 1
  fi
}

listener_pid() {
  local row
  row=$(ss -H -ltnp "sport = :$PORT") || return 1
  [[ "$row" != *$'\n'* && "$row" == *"127.0.0.1:$PORT "* ]] || return 1
  [[ "$row" =~ pid=([0-9]+), ]] || return 1
  [[ "${row#*pid=}" != *pid=* ]] || return 1
  printf '%s\n' "${BASH_REMATCH[1]}"
}

start_trial() {
  local log=$1 started
  require_free || return 1
  if [ "$WING_GATEWAY_CMD" = "$RUST_GATEWAY" ]; then
    touch -- "$EVIDENCE/rust-used" || return 1
  fi
  "$WING" start --host 127.0.0.1 --port "$PORT" 2>&1 | tee "$EVIDENCE/$log.start" || return 1
  started=$(sed -n 's/^Gateway started (PID \([0-9][0-9]*\),.*/\1/p' "$EVIDENCE/$log.start")
  PID=$(listener_pid) || return 1
  test "$PID" = "$started" || return 1
  ss -H -ltnp "sport = :$PORT" | tee "$EVIDENCE/$log.listener" || return 1
  curl --noproxy '*' -fsS --max-time 5 "$URL/api/health" | tee "$EVIDENCE/$log.health" || return 1
  python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); sys.exit(not (d["service"]=="wing-gateway" and d["status"]=="ok"))' "$EVIDENCE/$log.health" || return 1
  "$WING" status | tee "$EVIDENCE/$log.status" || return 1
  grep -Fxq 'Gateway is running' "$EVIDENCE/$log.status" || return 1
  grep -Fxq "  Endpoint: ws://127.0.0.1:$PORT/ws" "$EVIDENCE/$log.status"
}

verify_rust() {
  test "$(readlink -f -- "/proc/$PID/exe")" = "$RUST_GATEWAY" || return 1
  printf '%s  %s\n' "$RUST_SHA256" "/proc/$PID/exe" | sha256sum -c -
}

verify_python() {
  local shebang interpreter image
  IFS= read -r shebang < "$PY_GATEWAY" || return 1
  [[ "$shebang" == '#!/'* ]] || return 1
  interpreter=${shebang:2}
  image=$(readlink -f -- "/proc/$PID/exe") || return 1
  test "$image" = "$(realpath -e -- "$interpreter")" || return 1
  tr '\0' '\n' < "/proc/$PID/cmdline" | grep -Fx -- "$PY_GATEWAY" || return 1
  printf 'Python PID=%s EXE=%s\n' "$PID" "$image"
}

live_wing() {
  test "$(listener_pid)" = "$PID" || return 1
  # 当前命令只能连接，不能自动拉起未经核对的进程。
  WING_GATEWAY_CMD=/dev/null "$WING" "$@" || return 1
  test "$(listener_pid)" = "$PID"
}

check_history() {
  python3 - "$@" <<'PYTHON'
import json
import sys


def read(path):
    with open(path, encoding="utf-8") as log:
        rows = json.load(log)
    if not isinstance(rows, list) or not all(isinstance(row, dict) for row in rows):
        sys.exit("历史格式异常，停止发送并保留现场")
    return rows


def answered(row, marker):
    return (row.get("role") == "assistant" and row.get("content") == marker
            and isinstance(row.get("turn_result"), dict)
            and row["turn_result"].get("is_error") is False)


mode, path, marker, *args = sys.argv[1:]
rows = read(path)
if mode == "anchor":
    if not any(answered(row, marker) for row in rows):
        sys.exit("缺少含精确标记的成功助手消息，停止发送并保留现场")
    if args and rows != read(args[0]):
        sys.exit("历史与切换前不一致，停止发送并保留现场")
elif mode == "appended":
    before, prompt, *tool = args
    old = read(before)
    added = rows[len(old):]
    if (added and added[0].get("role") == "user" and added[0].get("sender") == "system"
            and str(added[0].get("content", "")).startswith("[System Reminder] Your available tools have changed.\n")):
        added = added[1:]
    roles = ["user", "assistant", "tool", "assistant"] if tool else ["user", "assistant"]
    if (rows[:len(old)] != old or [row.get("role") for row in added] != roles
            or added[0].get("sender") != "user" or added[0].get("content") != prompt
            or not answered(added[-1], marker)):
        sys.exit("历史前缀、新用户消息或最终助手标记不符，停止并保留现场")
    if tool:
        [call_id] = tool
        if (added[1].get("tool_calls") != [{"id": call_id, "name": "Write", "arguments": {
                "path": "wing-poc.txt", "content": marker + "\n"}}]
                or added[2].get("tool_call_id") != call_id or added[2].get("tool_success") is not True):
            sys.exit("历史未保存配对的成功 Write，停止并保留现场")
else:
    sys.exit("未知历史检查模式")
PYTHON
}

check_turn() {
  python3 - "$SID" "$TRIAL/workspace" "$@" <<'PYTHON'
import json
import re
import sys

sid, workspace, path, marker, mode = sys.argv[1:]
with open(path, encoding="utf-8") as log:
    frames = [json.loads(line) for line in log]
results = [frame for frame in frames if frame.get("type") == "result"]
init = [frame for frame in frames if (frame.get("type"), frame.get("subtype")) == ("system", "init")]
if len(results) != 1 or len(init) != 1 or frames[-1] is not results[0]:
    sys.exit("缺少唯一初始化或终态回执，请停止写入并核对现场")
result = results[0]
actual_sid = result.get("session_id")
if (not isinstance(actual_sid, str) or not re.fullmatch(r"[A-Za-z0-9_-]+", actual_sid)
        or (sid and actual_sid != sid) or init[0].get("session_id") != actual_sid
        or init[0].get("cwd") != workspace or result.get("subtype") != "success"
        or result.get("is_error") is not False or result.get("result") != marker):
    sys.exit("回执的会话、工作区、结果或标记不符，请停止并核对现场")
blocks = [block for frame in frames for block in frame.get("message", {}).get("content", [])
          if isinstance(block, dict)]
calls = [block for block in blocks if block.get("type") == "tool_use"]
receipts = [block for block in blocks if block.get("type") == "tool_result"]
if mode == "text":
    if init[0].get("tools") != [] or calls or receipts:
        sys.exit("仍有工具启用或调用，请停止并核对副作用")
    print(actual_sid)
elif mode == "write":
    if len(calls) != 1 or len(receipts) != 1 or calls[0].get("name") != "Write":
        sys.exit("没有得到唯一 Write 调用和工具回执，请停止并核对现场")
    call, receipt = calls[0], receipts[0]
    call_id = call.get("id")
    if (not isinstance(call_id, str) or not call_id or init[0].get("tools") != ["Write"]
            or call.get("input") != {"path": "wing-poc.txt", "content": marker + "\n"}
            or receipt.get("tool_use_id") != call_id or receipt.get("is_error") is not False):
        sys.exit("Write 路径、内容或成功回执不符，请停止并核对现场")
    print(call_id)
else:
    sys.exit("未知轮次检查模式")
PYTHON
}

snapshot_tar() {
  test -d "$1" && test ! -L "$1" || return 1
  tar --sort=name --format=gnu --numeric-owner -C "$1" -cf - .
}

verify_snapshot() {
  snapshot_tar "$1" | sha256sum -c "$EVIDENCE/baseline.sha256"
}

check_cutback_trial() {
  local receipt status core sessions expected
  require_free || return 1
  core="$WING_HOME/core"
  sessions="$WING_SESSIONS_PATH"
  test "$core" = "$TRIAL/wing/core" && test "$sessions" = "$TRIAL/sessions" || return 1
  if [ "$(realpath -e -- "$core")" != "$core" ] || [ "$(realpath -e -- "$sessions")" != "$sessions" ]; then
    echo '检查根不存在或经链接解析，保持停写' >&2
    return 1
  fi
  printf '%s  %s\n' "$RUST_SHA256" "$RUST_GATEWAY" | sha256sum -c - || return 1
  receipt=$(mktemp "$EVIDENCE/cutback.XXXXXXXX") || return 1
  if WING_HOME="$WING_HOME" WING_SESSIONS_PATH="$sessions" \
    "$RUST_GATEWAY" --check-cutback > "$receipt" 2> "$receipt.stderr"; then
    status=0
  else
    status=$?
  fi
  printf '%s\n' "$status" > "$receipt.exit" || return 1
  printf '回切检查退出 %s，回执 %s\n' "$status" "$receipt"
  cat -- "$receipt" || return 1
  cat -- "$receipt.stderr" >&2 || return 1
  if [ "$status" -ne 0 ]; then
    echo '保持停写，禁止启动 Python' >&2
    return "$status"
  fi
  expected=$(python3 -c 'import json,sys; a,b=map(lambda p:json.dumps(p,ensure_ascii=False),sys.argv[1:]); print(f"Cutback check passed for core {a} and sessions {b}.")' "$core" "$sessions") || return 1
  if [ -s "$receipt.stderr" ] || [ "$(cat -- "$receipt")" != "$expected" ]; then
    echo '回执未确认所选的 core 与 sessions，保持停写' >&2
    return 1
  fi
}

wait_trial_exit() {
  for ((attempt=0; attempt<50; attempt++)); do
    if ! kill -0 "$PID" 2>/dev/null; then
      require_free
      return
    fi
    sleep 0.2
  done
  printf 'PID %s 仍在，停止切换\n' "$PID" >&2
  return 1
}

stop_trial() {
  test "$(listener_pid)" = "$PID" || return 1
  "$WING" status | grep -Fx "  Endpoint: ws://127.0.0.1:$PORT/ws" || return 1
  "$WING" stop || return 1
  wait_trial_exit
}
```

启动或身份检查失败时停止后续步骤。查看试验目录下 `wing/core/logs/gateway.log`、启动回执及 `ss`。`Gateway already running` 或五秒超时都不能确认候选已启动。只处理经核实属于试验的进程，等旧 PID 消失且端口释放。不要修改或删除锁文件来绕过拒绝。网关还会检查 Wing core 和会话根的实例锁，切换仍需确保快照无任何写入者。

## 4. 验证会话、写入和重启

**首次 Python 启动前重新确认这一份 `trial` 的来源。** 它必须来自已核对的仅 Python 写过的冷备，或全新合成空根，而且导入后从未交给 Rust。再填 `FIRST_SOURCE`，与本次导入记录对应。若曾交给 Rust、可能有未决记录、来源不清或换过副本，保持停写并按第 5 节处理。`rust-used` 只阻止在同一试验目录重跑首次启动。

选择已审计工作区中的普通短会话，或把 `SID` 留空新建合成会话。已有会话应在最近 100 条中有一条成功助手消息，其完整正文等于 `BASELINE_MARKER`；选足够短的会话，使本次追加后仍能比较完整的已采样前缀。下面先启动并确认 Python 进程，随后才允许新建会话。`live_wing` 只连接已核对的监听 PID，禁止单条命令隐式启动网关。

```bash
FIRST_SOURCE=''
case "$FIRST_SOURCE" in
  python-only-cold|new-synthetic) ;;
  *) echo '未确认来源，禁止首次启动 Python；按第 5 节处理' >&2; exit 1 ;;
esac
test "$FIRST_SOURCE" = "$(cat -- "$ROOT/source-kind")"
if [ "$FIRST_SOURCE" = new-synthetic ]; then
  FIRST_ENTRY=$(find -P "$WING_SESSIONS_PATH" -mindepth 1 -print -quit)
  test -z "$FIRST_ENTRY"
  test ! -e "$WING_HOME/core/wing.db"
  test ! -L "$WING_HOME/core/wing.db"
fi
test ! -e "$EVIDENCE/rust-used"
test ! -L "$EVIDENCE/rust-used"
export WING_GATEWAY_CMD="$PY_GATEWAY"
start_trial python-before
verify_python | tee "$EVIDENCE/python-before.image"
cd "$TRIAL/workspace"
SID='' # 已有会话把其实际 session_id 填入引号
BASELINE_MARKER='WING-POC-SEED'
if [ -z "$SID" ]; then
  SEED_PROMPT='请只回答 WING-POC-SEED。'
  live_wing --tools , -p "$SEED_PROMPT" --output-format stream-json </dev/null | tee "$EVIDENCE/python-seed.ndjson"
  SID=$(check_turn "$EVIDENCE/python-seed.ndjson" "$BASELINE_MARKER" text)
else
  SEED_PROMPT=''
fi
[[ "$SID" =~ ^[A-Za-z0-9_-]+$ ]]
live_wing tail "$SID" -n 100 --json > "$EVIDENCE/python-before.history.json"
check_history anchor "$EVIDENCE/python-before.history.json" "$BASELINE_MARKER"
if [ -n "$SEED_PROMPT" ]; then
  printf '[]\n' > "$EVIDENCE/python-empty.history.json"
  check_history appended "$EVIDENCE/python-before.history.json" "$BASELINE_MARKER" \
    "$EVIDENCE/python-empty.history.json" "$SEED_PROMPT"
fi
printf '%s\n' "$SID" > "$EVIDENCE/session-id"
printf '%s\n' "$BASELINE_MARKER" > "$EVIDENCE/baseline-marker"
stop_trial
test ! -e "$ROOT/baseline"
test ! -L "$ROOT/baseline"
snapshot_tar "$TRIAL" | sha256sum > "$EVIDENCE/baseline.sha256"
cp -a -- "$TRIAL" "$ROOT/baseline"
verify_snapshot "$ROOT/baseline"
```

`baseline` 是首次 Rust 启动前、由已退出的 Python 网关写成的完整试验备份。将它与摘要留作只读。基线摘要覆盖完整快照，包括两份实例锁文件。切换后先比较历史，再用明确的 `Write` 工具完成一次试验文件写入。目标须原先不存在，回执、历史和磁盘上的内容都应一致。

```bash
export WING_GATEWAY_CMD="$RUST_GATEWAY"
start_trial rust-first
verify_rust
live_wing tail "$SID" -n 100 --json > "$EVIDENCE/rust-before.history.json"
check_history anchor "$EVIDENCE/rust-before.history.json" "$BASELINE_MARKER" "$EVIDENCE/python-before.history.json"
test ! -e wing-poc.txt
test ! -L wing-poc.txt
WRITE_PROMPT='用 Write 新建 wing-poc.txt，只写入 WING-POC-RUST 和换行，成功后只回答 WING-POC-RUST。'
live_wing -r "$SID" --tools Write -p "$WRITE_PROMPT" --output-format stream-json </dev/null | tee "$EVIDENCE/rust-write.ndjson"
WRITE_ID=$(check_turn "$EVIDENCE/rust-write.ndjson" 'WING-POC-RUST' write)
printf 'WING-POC-RUST\n' | cmp - wing-poc.txt
live_wing tail "$SID" -n 100 --json > "$EVIDENCE/rust-after.history.json"
check_history appended "$EVIDENCE/rust-after.history.json" 'WING-POC-RUST' \
  "$EVIDENCE/rust-before.history.json" "$WRITE_PROMPT" "$WRITE_ID"
```

分两步重启，每一步都核对身份与退出。两次续聊都用原 SID。`--tools ,` 为原版 CLI 明确传入空工具列表，会更新试验会话的工具配置。核对回执及历史中的新助手消息都给出预期标记，试验文件内容保持一致。网关可能在轮次前记录一条工具列表变更通知，该通知随历史保存。模型请求可能保留旧工具声明，以下检查以本轮实际工具集、回执和文件为准。

```bash
stop_trial
start_trial rust-restarted
verify_rust
live_wing tail "$SID" -n 100 --json > "$EVIDENCE/rust-restarted.history.json"
check_history anchor "$EVIDENCE/rust-restarted.history.json" 'WING-POC-RUST' "$EVIDENCE/rust-after.history.json"
RESUME_PROMPT='上一轮写入的试验标记是什么？请只回答标记。'
live_wing -r "$SID" --tools , -p "$RESUME_PROMPT" --output-format stream-json </dev/null | tee "$EVIDENCE/rust-resume.ndjson"
check_turn "$EVIDENCE/rust-resume.ndjson" 'WING-POC-RUST' text
printf 'WING-POC-RUST\n' | cmp - wing-poc.txt
live_wing tail "$SID" -n 100 --json > "$EVIDENCE/rust-resumed.history.json"
check_history appended "$EVIDENCE/rust-resumed.history.json" 'WING-POC-RUST' \
  "$EVIDENCE/rust-restarted.history.json" "$RESUME_PROMPT"
stop_trial
```

## 5. 回切 Python 或从备份还原

Rust 用过、可能有未决记录或来源不明的数据，每次交给 Python 前都要重新做离线原生检查。适用第 2 节限制时，保持实际原本配对的 `core` 和会话根，先在停写状态完整保全，再在这对根上按下文检查及恢复。试验函数只用于本例的路径。其他部署以原部署账号和真实绝对路径直接执行，例如 `WING_HOME=/实际/Wing根 WING_SESSIONS_PATH=/实际/会话根 "$RUST_GATEWAY" --check-cutback`。核对回执，使用同一配对交接。先结束旧轮次、退出 Rust 和 Python，关闭能自动重启的客户端和任务，并排除备份、SQLite 工具等其他直接写入者。用启动回执核对旧 PID 已退出，再确认端口空闲。空端口不代表数据已停写。检查、查看回执和启动 Python 之间保持独占，检查退出会释放实例锁。

`check_cutback_trial` 直接执行同版 Rust ELF 的 `--check-cutback`，不启动网关、不监听、不修复业务数据，可能更新实例锁的占用元数据。两个根必须是本机真实目录且与切回启动使用的根相同。`WING_HOME` 指包含 `core` 的外层目录。实际部署未设置会话覆盖时，省略 `WING_SESSIONS_PATH` 的默认值是 `WING_HOME/core/sessions`；本例始终显式传入已审计的外置会话根。调用只带 `--check-cutback`，不要加端口等启动参数。

| 退出码 | 处置 |
|---|---|
| `0` | 核对 `Cutback check passed` 回执里的 `core` 和 `sessions` 都是这次将打开的根。保持停写，才允许启动 Python。 |
| `1` | 拒绝或无法确认。保存回执和原数据。路径正确却有未决写入、发布、移动、SQLite 等问题时，走下方 Rust 恢复重检或完整备份还原。 |
| `2` | 参数错误，按本节单一参数命令重检。 |
| `75` | 实例锁被占用。查清占用者并等它完全退出后重检。 |

任一非零、回执缺失或根不符都保持停写。确认检查通过后，显式指定 Python，查看同 SID 历史，做一次无工具副作用的续聊并核对新增轮次。

```bash
check_cutback_trial
SID=$(cat -- "$EVIDENCE/session-id")
export WING_GATEWAY_CMD="$PY_GATEWAY"
start_trial python-return
verify_python
live_wing tail "$SID" -n 100 --json > "$EVIDENCE/python-return.history.json"
check_history anchor "$EVIDENCE/python-return.history.json" 'WING-POC-RUST' "$EVIDENCE/rust-resumed.history.json"
RETURN_PROMPT='回切后，请只回答上一轮的试验标记。'
live_wing -r "$SID" --tools , -p "$RETURN_PROMPT" --output-format stream-json </dev/null | tee "$EVIDENCE/python-resume.ndjson"
check_turn "$EVIDENCE/python-resume.ndjson" 'WING-POC-RUST' text
printf 'WING-POC-RUST\n' | cmp - wing-poc.txt
live_wing tail "$SID" -n 100 --json > "$EVIDENCE/python-resumed.history.json"
check_history appended "$EVIDENCE/python-resumed.history.json" 'WING-POC-RUST' \
  "$EVIDENCE/python-return.history.json" "$RETURN_PROMPT"
stop_trial
```

### 故障退出后重新进入试验环境

若干净 shell 已退出，在试验机用原 `ROOT`、原端口和原可执行路径重跑第 3 节的两个代码块。它们可重复执行，遇到 `trial` 正等待换入时会停留在 `ROOT`。核对最近一次启动回执和 `ss`，必要时检查看似已不监听但仍存活的 PID。只在已核实该 PID 属于这个试验的情况下执行下面的分支。已经停机则跳过该分支。若 PID、目录或程序身份无法确认，暂停切换与恢复。重入后仍须执行新的离线检查，先前回执不能用于本次启动。

```bash
PID='替换为启动回执中的仍存活 PID'
[[ "$PID" =~ ^[1-9][0-9]*$ ]]
grep -Fzxq -- "WING_HOME=$WING_HOME" "/proc/$PID/environ"
grep -Fzxq -- "WING_SESSIONS_PATH=$WING_SESSIONS_PATH" "/proc/$PID/environ"
grep -Fzxq -- "$PORT" "/proc/$PID/cmdline"
if [ "$(readlink -f -- "/proc/$PID/exe")" = "$RUST_GATEWAY" ]; then
  verify_rust
else
  verify_python
fi
kill -TERM "$PID"
wait_trial_exit
```

### 拒绝后由 Rust 恢复再重检

进程已退出且其他写入者保持关闭时，先复制完整故障树留证。用同版 Rust 正常启动恢复，在本例读取受影响 SID 触发会话打开。先核对保全前的记录、恢复后的历史和外部副作用；会话显示成功或网关健康均不能替代回切检查。若有多处未决，按报错定位并处理受影响对象。停止 Rust，完整退出后重检。仍不能确认时保持停写，使用下面的已验完整备份；禁止手删 `.append-pending.json`、其他凭据、SQLite 附属文件或历史尾部，也不要在故障树上试启 Python。

```bash
require_free
INCIDENT=$(mktemp -d "$ROOT/incident.XXXXXXXX")
cp -a -- "$TRIAL" "$INCIDENT/trial"
snapshot_tar "$TRIAL" | sha256sum > "$INCIDENT/snapshot.sha256"
snapshot_tar "$INCIDENT/trial" | sha256sum -c "$INCIDENT/snapshot.sha256"
printf '故障现场保存在 %s\n' "$INCIDENT"
SID=$(cat -- "$EVIDENCE/session-id")
export WING_GATEWAY_CMD="$RUST_GATEWAY"
start_trial rust-recovery
verify_rust
live_wing tail "$SID" -n 100 --json > "$EVIDENCE/rust-recovery.history.json"
stop_trial
if [ -f "$EVIDENCE/rust-resumed.history.json" ]; then
  check_history anchor "$EVIDENCE/rust-recovery.history.json" 'WING-POC-RUST' "$EVIDENCE/rust-resumed.history.json"
fi
check_cutback_trial
```

核对恢复后的会话后，再按本节的 Python 回切段执行。历史应与确认的试验前缀一致；无法确认时保持停写。试验成功后若再开 Rust，下一次切回 Python 仍按同一根配对重新检查。

### 从已核验的试验备份恢复

停止所有写入者并确认旧 PID 已退出。`baseline` 是已确认的旧备份，故障留档 `incident.*` 或此次保全的 `result` 供排查。用 `baseline` 恢复会失去它之后的本地变更。下面先验证原基线，再验证暂存树，之后才移动目录。正常恢复会先把 `trial` 保留为 `result`，再把暂存副本换回试验路径。两次移动之间中断时，重新进入试验环境后运行同一段。若 `result` 和 `trial` 都在，本段只确认 `trial` 仍是已换入的快照。任一摘要不符时保持停机，将现有目录、摘要和日志原样留存供审计，避免覆盖或启动 Python。

```bash
cd "$ROOT"
require_free
verify_snapshot "$ROOT/baseline"
test ! -L "$TRIAL"
test ! -L "$ROOT/result"
test ! -L "$ROOT/restore"
test ! -L "$ROOT/restore/trial"
if [ -d "$ROOT/result" ] && [ -d "$TRIAL" ]; then
  verify_snapshot "$TRIAL"
else
  if [ -d "$ROOT/result" ]; then
    test ! -e "$TRIAL"
  else
    test ! -e "$ROOT/result"
    test -d "$TRIAL"
  fi
  mkdir -p -- "$ROOT/restore"
  if [ ! -e "$ROOT/restore/trial" ]; then
    cp -a -- "$ROOT/baseline" "$ROOT/restore/trial"
  fi
  verify_snapshot "$ROOT/restore/trial"
  if [ -d "$TRIAL" ]; then mv -T -- "$TRIAL" "$ROOT/result"; fi
  mv -T -- "$ROOT/restore/trial" "$TRIAL"
  verify_snapshot "$TRIAL"
fi
```

```bash
require_free
test -d "$ROOT/result"
test ! -L "$ROOT/result"
verify_snapshot "$ROOT/baseline"
verify_snapshot "$TRIAL"
check_cutback_trial
SID=$(cat -- "$EVIDENCE/session-id")
BASELINE_MARKER=$(cat -- "$EVIDENCE/baseline-marker")
cd "$TRIAL/workspace"
export WING_GATEWAY_CMD="$PY_GATEWAY"
start_trial python-restored
verify_python
live_wing tail "$SID" -n 100 --json > "$EVIDENCE/python-restored.history.json"
check_history anchor "$EVIDENCE/python-restored.history.json" "$BASELINE_MARKER" "$EVIDENCE/python-before.history.json"
stop_trial
```

如果在最后一段的离线检查期间或之后中断，锁登记可能已变化。旧回执不能用于启动，完整摘要也不能忽略锁文件。保持停写，核对旧 PID 已退出，按下段保存整个中断副本，再从本节的换入备份步骤重新做完整验证和离线检查。可信 `baseline` 和已保全的 `result` 都应留在原处。

```bash
cd "$ROOT"
require_free
test -d "$ROOT/result" && test ! -L "$ROOT/result" || exit 1
verify_snapshot "$ROOT/baseline"
test -d "$TRIAL" && test ! -L "$TRIAL" || exit 1
ATTEMPT=$(mktemp -d "$ROOT/restore-attempt.XXXXXXXX")
snapshot_tar "$TRIAL" | sha256sum > "$ATTEMPT/snapshot.sha256"
mv -T -- "$TRIAL" "$ATTEMPT/trial"
snapshot_tar "$ATTEMPT/trial" | sha256sum -c "$ATTEMPT/snapshot.sha256"
printf '中断副本保存在 %s\n' "$ATTEMPT"
```

核对还原后的会话、文件与快照时点一致。保留原始离线备份、`result`、`baseline` 和私有证据。原环境需要灾难恢复时，先停所有写入者，保留当时的数据，再按原路径对应关系恢复整套停机备份，保持停写，用同版原生检查核对恢复后的实际根，只有匹配的成功回执才允许用原 Python 网关复开。检查拒绝的备份也保持停机。试验目录不用于覆盖原环境。

## 写入结果未知或存量无法识别

- 超时、断线、收口错误、历史恢复或提交状态不明，都可能发生在写入已经生效之后。立即停止本会话及相关任务的后续写入，保留 SID、已有请求 ID、客户端输出、网关日志和时间。停机后在原试验现场只复制或直接读取已保存的回执、日志、磁盘历史和目标文件，核对该轮输入、工具调用和结果。`wing tail` 可能自动启动网关或恢复会话。要用它或重启排查，先保存完整现场，再操作另一个隔离副本。恢复本地备份后仍须独立核对可能已经发生的外部副作用。不要盲重试、换请求 ID 再发、覆盖文件或手改历史、数据库版本或恢复记录。
- Rust 对检测到的部分历史追加不确定性保留恢复信息，并可封锁后续写入或拒绝已使用的请求 ID。此保护有作用域，工具文件可能先落盘、后续事件才失败，客户端断线也可能错过成功回执。只有确认原操作未执行且无副作用时，才重新执行；仍无法判定就保留现场并回到已知完好的备份。
- Rust 对超出支持范围的主 `wing.db` 版本拒绝相应数据库打开或迁移，但健康接口仍可能正常。其他存量文件和配置没有统一的兼容性闸门。服务可能进入 Setup，部分列表可能返回空结果，个别会话也可能读取失败。配置异常、数据缺失或历史形状异常时停止验证并保存现场。不要把健康检查通过当成兼容性或写入成功的证明。
