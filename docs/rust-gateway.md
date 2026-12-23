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

1. 先在原环境结束正在执行的轮次，关闭客户端及自动启动任务，用原管理方式停止原网关。根据原环境实际端口确认监听已消失、对应进程已退出。停止对同一目录写入的其他工具。确认停写前不要复制。`wing stop` 返回或健康检查失败时，仍要等进程退出。
2. 确认原进程实际使用的目录。`${WING_HOME:-$HOME/.wing}` 下含 `core/config.yaml`、`core/wing.db`、其他数据库和客户端配置。会话根默认是其 `core/sessions`，也可能由 `WING_SESSIONS_PATH` 指到外部。保留整个会话根（含 `.archive`、元数据、历史、外部化内容和附件）与工作区；数据库与同目录存在的 `-wal`、`-shm`、`-journal` 一起复制。检查并另存所有外置资源。先查明符号链接、挂载点和外部依赖；以下命令用于一个已审计、无嵌套挂载的工作区，以及默认或位于 Wing 根之外的会话目录。
3. 在停写窗口，从原数据制作私有离线备份。以下三个源路径换成已核实的绝对路径。备份目录放在源树之外的私有卷，并保留源路径与备份的对应关系。副本可能含历史、密钥和内网地址，按敏感数据保管。

```bash
set -euo pipefail
umask 077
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
printf '%s\n' "$BACKUP"
```

保留这份原始备份离线，需要试验时只把一份副本导入试验机。先完成隔离，再启动任何客户端或网关。下面的 `BACKUP` 指导入副本的绝对路径。`ROOT` 是私有试验目录，留存结果时请避开会自动清理的临时卷。

```bash
set -euo pipefail
umask 077
BACKUP=$(realpath -e '/试验机/导入的备份')
ROOT=$(mktemp -d)
TRIAL=$ROOT/trial
cp -a -- "$BACKUP" "$TRIAL"
SESSIONS_REL=$(cat -- "$TRIAL/sessions-relative")
case "$SESSIONS_REL" in wing/core/sessions|sessions) ;; *) exit 1 ;; esac
printf '%s\n' "$SESSIONS_REL" > "$ROOT/sessions-relative"
printf 'ROOT=%s\nTRIAL=%s\n' "$ROOT" "$TRIAL"
```

在试验机上检查并调整 **`TRIAL` 中的副本**，完成后才进入下一节。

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
case "$SESSIONS_REL" in wing/core/sessions|sessions) ;; *) exit 1 ;; esac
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
  local shebang interpreter
  IFS= read -r shebang < "$PY_GATEWAY" || return 1
  [[ "$shebang" == '#!/'* ]] || return 1
  interpreter=${shebang:2}
  test "$(readlink -f -- "/proc/$PID/exe")" = "$(realpath -e -- "$interpreter")" || return 1
  tr '\0' '\n' < "/proc/$PID/cmdline" | grep -Fx -- "$PY_GATEWAY"
}

check_history() {
  python3 - "$@" <<'PYTHON'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as log:
    rows = json.load(log)
if not isinstance(rows, list) or not rows or sys.argv[2] not in json.dumps(rows, ensure_ascii=False):
    sys.exit("缺少预期历史或标记，停止发送并保留现场")
if len(sys.argv) == 4:
    with open(sys.argv[3], encoding="utf-8") as reference:
        if rows != json.load(reference):
            sys.exit("历史与切换前不一致，停止发送并保留现场")
PYTHON
}

check_turn() {
  python3 - "$SID" "$@" <<'PYTHON'
import json
import sys

with open(sys.argv[2], encoding="utf-8") as log:
    frames = [json.loads(line) for line in log]
results = [frame for frame in frames if frame.get("type") == "result"]
if len(results) != 1:
    sys.exit("没有收到唯一的轮次回执，请停止写入并核对现场")
result = results[0]
if (result.get("session_id"), result.get("subtype"), result.get("is_error")) != (sys.argv[1], "success", False):
    sys.exit("轮次未成功或会话 ID 不符，请停止写入并核对现场")
if len(sys.argv) == 4:
    init = [frame.get("tools") for frame in frames if frame.get("subtype") == "init"]
    blocks = (block for frame in frames for block in frame.get("message", {}).get("content", [])
              if isinstance(block, dict))
    if init != [[]] or any(block.get("type") in {"tool_use", "tool_result"} for block in blocks):
        sys.exit("续聊仍有工具启用或调用，请停止并核对副作用")
    if str(result.get("result", "")).strip() != sys.argv[3]:
        sys.exit("续聊未返回预期标记，请停止并核对历史")
PYTHON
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

先用 Python 验证所选的普通、未归档会话，记下同一个 `SID` 的历史。若需要创建合成会话，可先用原版 `wing -p '记录试验标记 WING-POC-SEED' --output-format stream-json`，从成功 `result` 的 `session_id` 取值。`SID` 必须属于已检查的工作区，保留的命令输出只放在私有证据目录。

```bash
export WING_GATEWAY_CMD="$PY_GATEWAY"
start_trial python-before
verify_python
SID='替换为试验会话的 session_id'
BASELINE_MARKER='WING-POC-SEED'
"$WING" tail "$SID" --json > "$EVIDENCE/python-before.history.json"
check_history "$EVIDENCE/python-before.history.json" "$BASELINE_MARKER"
printf '%s\n' "$SID" > "$EVIDENCE/session-id"
printf '%s\n' "$BASELINE_MARKER" > "$EVIDENCE/baseline-marker"
stop_trial
test ! -e "$ROOT/baseline"
cp -a -- "$TRIAL" "$ROOT/baseline"
diff -qr --no-dereference -- "$ROOT/baseline" "$TRIAL"
tar --sort=name --format=gnu --numeric-owner -C "$ROOT/baseline" -cf - . | sha256sum > "$EVIDENCE/baseline.sha256"
```

`baseline` 是已校验且停写的试验备份。保持它和摘要文件只供读取。若使用自己准备的会话，把 `BASELINE_MARKER` 换成该会话最近十条消息里已知的文本。切换前后的最近十条历史须一致。用试验模板允许的本地写文件工具执行下面一轮。先确保目标文件从未存在，再核对 `result` 成功、SID 相同、会话历史及文件内容。若模板需要授权，仅允许这次试验文件写入。

```bash
export WING_GATEWAY_CMD="$RUST_GATEWAY"
start_trial rust-first
verify_rust
"$WING" tail "$SID" --json > "$EVIDENCE/rust-before.history.json"
check_history "$EVIDENCE/rust-before.history.json" "$BASELINE_MARKER" "$EVIDENCE/python-before.history.json"
test ! -e wing-poc.txt
test ! -L wing-poc.txt
"$WING" -r "$SID" -p '在当前试验工作区新建 wing-poc.txt，只写入 WING-POC-RUST 和换行，完成后报告结果。' \
  --output-format stream-json </dev/null | tee "$EVIDENCE/rust-write.ndjson"
check_turn "$EVIDENCE/rust-write.ndjson"
printf 'WING-POC-RUST\n' | cmp - wing-poc.txt
"$WING" tail "$SID" --json > "$EVIDENCE/rust-after.history.json"
check_history "$EVIDENCE/rust-after.history.json" 'WING-POC-RUST'
```

分两步重启，每一步都核对身份与退出。两次续聊都用原 SID。`--tools ,` 为原版 CLI 明确传入空工具列表，会更新试验会话的工具配置。核对回执中无工具调用、模型给出预期标记、试验文件内容保持一致。

```bash
stop_trial
start_trial rust-restarted
verify_rust
"$WING" tail "$SID" --json > "$EVIDENCE/rust-restarted.history.json"
check_history "$EVIDENCE/rust-restarted.history.json" 'WING-POC-RUST' "$EVIDENCE/rust-after.history.json"
"$WING" -r "$SID" --tools , -p '上一轮写入的试验标记是什么？请只回答标记，不要再写文件。' \
  --output-format stream-json </dev/null | tee "$EVIDENCE/rust-resume.ndjson"
check_turn "$EVIDENCE/rust-resume.ndjson" 'WING-POC-RUST'
printf 'WING-POC-RUST\n' | cmp - wing-poc.txt
"$WING" tail "$SID" --json > "$EVIDENCE/rust-resumed.history.json"
check_history "$EVIDENCE/rust-resumed.history.json" '上一轮写入的试验标记是什么？'
stop_trial
```

## 5. 回切 Python 或从备份还原

只有在 Rust 确认退出、写入结果已核对时，才在试验数据上回切 Python。查看同 SID 的历史，做一次无工具副作用的续聊并核对新增轮次。切回时显式指定 Python，避免自动发现再次找到候选 ELF。

```bash
export WING_GATEWAY_CMD="$PY_GATEWAY"
start_trial python-return
verify_python
"$WING" tail "$SID" --json > "$EVIDENCE/python-return.history.json"
check_history "$EVIDENCE/python-return.history.json" 'WING-POC-RUST' "$EVIDENCE/rust-resumed.history.json"
"$WING" -r "$SID" --tools , -p '读出上一轮的试验标记，不要调用工具或写文件。' \
  --output-format stream-json </dev/null | tee "$EVIDENCE/python-resume.ndjson"
check_turn "$EVIDENCE/python-resume.ndjson" 'WING-POC-RUST'
printf 'WING-POC-RUST\n' | cmp - wing-poc.txt
"$WING" tail "$SID" --json > "$EVIDENCE/python-resumed.history.json"
check_history "$EVIDENCE/python-resumed.history.json" '读出上一轮的试验标记'
stop_trial
```

### 故障退出后重新进入试验环境

若干净 shell 已退出，在试验机用原 `ROOT`、原端口和原可执行路径重跑第 3 节的两个代码块。它们可重复执行，遇到 `trial` 正等待换入时会停留在 `ROOT`。核对最近一次启动回执和 `ss`，必要时检查看似已不监听但仍存活的 PID。只在已核实该 PID 属于这个试验的情况下执行下面的分支。已经停机则跳过该分支。若 PID、目录或程序身份无法确认，暂停切换与恢复，先通过试验机的进程管理确认状态。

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

### 从已核验的试验备份恢复

停止所有写入者并确认旧 PID 已退出，再执行下面的命令。先保留试验结果，然后把备份副本换回原试验路径，保持已经审计的绝对引用有效。若在两次移动之间中断，重新进入试验环境并执行同一段，它会继续换入已复制的暂存副本。若 `result` 和 `trial` 都在，移动分支会停止，请先核对是否已完成换入；已经换入可直接执行最后的 Python 验证。

```bash
cd "$ROOT"
require_free
tar --sort=name --format=gnu --numeric-owner -C "$ROOT/baseline" -cf - . | sha256sum -c "$EVIDENCE/baseline.sha256"
test ! -L "$ROOT/result"
test ! -L "$ROOT/restore"
test ! -L "$ROOT/restore/trial"
if [ -d "$ROOT/result" ]; then
  test ! -e "$TRIAL"
  test ! -L "$TRIAL"
else
  test ! -e "$ROOT/result"
  test -d "$TRIAL"
  mkdir -p -- "$ROOT/restore"
  if [ ! -e "$ROOT/restore/trial" ]; then
    cp -a -- "$ROOT/baseline" "$ROOT/restore/trial"
  fi
  diff -qr --no-dereference -- "$ROOT/baseline" "$ROOT/restore/trial"
  mv -T -- "$TRIAL" "$ROOT/result"
fi
diff -qr --no-dereference -- "$ROOT/baseline" "$ROOT/restore/trial"
mv -T -- "$ROOT/restore/trial" "$TRIAL"
diff -qr --no-dereference -- "$ROOT/baseline" "$TRIAL"
```

```bash
SID=$(cat -- "$EVIDENCE/session-id")
BASELINE_MARKER=$(cat -- "$EVIDENCE/baseline-marker")
cd "$TRIAL/workspace"
export WING_GATEWAY_CMD="$PY_GATEWAY"
start_trial python-restored
verify_python
"$WING" tail "$SID" --json > "$EVIDENCE/python-restored.history.json"
check_history "$EVIDENCE/python-restored.history.json" "$BASELINE_MARKER" "$EVIDENCE/python-before.history.json"
stop_trial
```

核对还原后的会话、文件与快照时点一致。保留原始离线备份、`result`、`baseline` 和私有证据。原环境需要灾难恢复时，先停所有写入者，保留当时的数据，再按原路径对应关系恢复整套停机备份，验证后用原 Python 网关复开。试验目录不用于覆盖原环境。

## 写入结果未知或存量无法识别

- 超时、断线、收口错误、历史恢复或提交状态不明，都可能发生在写入已经生效之后。立即停止本会话及相关任务的后续写入，保留 SID、已有请求 ID、客户端输出、网关日志和时间。停机后在原试验现场只复制或直接读取已保存的回执、日志、磁盘历史和目标文件，核对该轮输入、工具调用和结果。`wing tail` 可能自动启动网关或恢复会话。要用它或重启排查，先保存完整现场，再操作另一个隔离副本。恢复本地备份后仍须独立核对可能已经发生的外部副作用。不要盲重试、换请求 ID 再发、覆盖文件或手改历史、数据库版本或恢复记录。
- Rust 对检测到的部分历史追加不确定性保留恢复信息，并可封锁后续写入或拒绝已使用的请求 ID。此保护有作用域，工具文件可能先落盘、后续事件才失败，客户端断线也可能错过成功回执。只有确认原操作未执行且无副作用时，才重新执行；仍无法判定就保留现场并回到已知完好的备份。
- Rust 对超出支持范围的主 `wing.db` 版本拒绝相应数据库打开或迁移，但健康接口仍可能正常。其他存量文件和配置没有统一的兼容性闸门。服务可能进入 Setup，部分列表可能返回空结果，个别会话也可能读取失败。配置异常、数据缺失或历史形状异常时停止验证并保存现场。不要把健康检查通过当成兼容性或写入成功的证明。
