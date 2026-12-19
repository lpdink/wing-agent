#!/bin/bash
# 分组执行 + 结果汇总的执行器（make test / make check 共用）。
#
# 动机：逐组跑并直接把输出刷到 stdout 时，读的人（尤其是只看尾部输出的 agent）
# 只能看到最后一组的日志——前面的组过了没有、跑没跑，无从判断，于是常常整轮重跑。
#
# 行为：
#   1. 各组并行执行（组间互不依赖），输出各自收集到独立日志，不刷屏；
#   2. 失败组的详情贴在末尾**之前**；
#   3. 最后一段永远是结论块：逐组状态 + 统计 + 总用时 + 一句话结论。
# 这样即使 tail 给得很短，也能直接看到「过没过」，不需要重跑。
# 排查并发干扰时用 WING_TEST_SERIAL=1 退回串行。
#
# 用法：scripts/collect_output.sh [test|check|--budget]
set -uo pipefail

MODE="${1:-test}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2

case "$MODE" in
  test)
    LABELS=("python" "probe" "rust")
    CMDS=("make test-python" "make test-probe" "make test-rust")
    ;;
  check)
    LABELS=("python" "rust")
    CMDS=("make check-python" "make check-rust")
    ;;
  --budget)
    # 只回答"这一处算出来的份额是多少"，见下面的 `--budget` 出口。
    LABELS=()
    CMDS=()
    ;;
  *)
    echo "usage: $0 [test|check|--budget]" >&2
    exit 2
    ;;
esac

TMP_BASE="${TMPDIR:-/tmp}"
# 日志目录按 checkout 分开：一台机器上并行开几个 worktree 是常态，而每个 worktree
# 里都有 agent 在跑 `make test`。共用一个目录时并发两轮会互相覆盖 .code / .dur /
# *.log——实测出现过「失败的组被判成通过」
# （结论块读到了另一轮刚写下的 exit=0）。cksum 是 POSIX，macOS / Linux 都能用。
ROOT_TAG="$(printf '%s' "$ROOT" | cksum | cut -d' ' -f1)"
BASE_DIR="${TMP_BASE%/}/wing-${MODE}-logs-${ROOT_TAG}"
# 每一轮运行独占一个 run 目录：同一个 checkout 里并发两轮 `make test` 时，后起跑的
# 那一轮的 `rm -f *.code` 与就地截断的 `>*.log` 都不会再碰前一轮的文件——否则
# 「一轮的失败组」会被「另一轮的 exit=0」覆盖，结论块报出假绿
# （实测：python 组 exit=1 的那一轮，结论块印「✅ 全部通过」）。
# 时间戳给人看（与 `ls -lt` 的 mtime 一个时区），pid 拆开同一秒起跑的两轮。
RUN_ID="$(date +%Y%m%d-%H%M%S)-$$"
LOG_DIR="$BASE_DIR/$RUN_ID"
# 目录带 tag 之后每个曾经存在过的 checkout 都会留一份：worktree 按纪律收走后
# 没人回来删它。按目录里记下的 ROOT 判活，已消失的整份清掉。旧的无 tag 目录
# （`wing-<mode>-logs`）没有 root 记录，不碰。
for stale in "$TMP_BASE"/wing-*-logs-*; do
  [ -d "$stale" ] && [ "$stale" != "$BASE_DIR" ] || continue
  recorded="$(cat "$stale/root" 2>/dev/null || true)"
  if [ -n "$recorded" ] && [ ! -d "$recorded" ]; then
    rm -rf "$stale"
  fi
done
mkdir -p "$BASE_DIR"
printf '%s\n' "$ROOT" >"$BASE_DIR/root"

# ── 并行执行（组间互不依赖；各自输出入独立日志，避免互相刷屏）──────
# 串行执行时总耗时 = 各组之和；三组并行后 ≈ 最慢的一组。
# 需要排查并发干扰时：WING_TEST_SERIAL=1 make test
SERIAL="${WING_TEST_SERIAL:-0}"

# ── 编队预算（唯一的定义处）────────────────────────────────────
# 三组并行 ⇒ 每组都不独占整机。各自按"我独占"配并行度会把机器压到两倍以上超订
# （12 核上约 3×），**每一组都变慢**。
# 所以这里把份额算成**数值**发给各组（`WING_TEST_BUDGET_*`），各组只消费、不再各算一遍
# ——同一条公式各自再写一份必然分叉。probe 不在这里收：它是延迟受限而不是算力受限，
# 少给 worker 只会让它更慢。
# 不设这些变量时（单独跑一组）各组按独占配——一个人跑 `make test-rust` 应该拿满机器。
# 串行模式（WING_TEST_SERIAL=1）也不设：那时每组本来就独占。
# 除数 3 是调参常数（不是组数）：probe 不领份额、`check` 模式只有两组，两边都不按组数均分。
CORES=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)
SHARE=$(( CORES / 3 ))
[ "$SHARE" -gt 4 ] && SHARE=4
[ "$SHARE" -lt 2 ] && SHARE=2
if [ "$SERIAL" != "1" ]; then
  export WING_TEST_BUDGET_PYTEST=$SHARE
  export WING_TEST_BUDGET_RUST=$SHARE
fi

# `--budget`：把这一处算出来的份额打出来就退出（供 `scripts/bench_tests.py --selftest`
# 钉住公式；否则"全仓唯一的计算处"本身没有断言）。
if [ "$MODE" = "--budget" ]; then
  if [ "$SERIAL" = "1" ]; then echo "(serial: no budget)"; else echo "$SHARE"; fi
  exit 0
fi

# run 目录按需建：`--budget` 只要一个能记 root 的 BASE_DIR（跨 checkout 判活用），
# 不产 run 目录。
mkdir -p "$LOG_DIR"
# 存活标记：清理旧目录时据此跳过还在跑的那一轮（见下）。
printf '%s\n' "$$" >"$LOG_DIR/pid"
# RUN_ID 撞车的唯一路径是「同一秒起跑 + pid 复用」（前一轮已结束）：清一次，保证本轮
# 只读到本轮写下的 .code / .dur / .ms。
rm -f "$LOG_DIR"/*.code "$LOG_DIR"/*.dur "$LOG_DIR"/*.ms
# 同一个 checkout 只留最近 KEEP_RUNS 个 run 目录。目录名以定长时间戳开头，字典序即时间序
# （按 mtime 判不行：写日志会刷新它）。三条护栏：
#   - 还在跑的那一轮不删（`$old/pid` 里的进程活着）：长跑 / 挂起的那一轮正是最需要现场的
#     ——它跑得越久越容易被后来的轮次挤出窗口（一轮长跑 + 期间顺序跑 5 轮就够，不需要
#     同时 6 轮并发）；
#   - 只删名字比本轮小的：run 名用的是本地时间，夏令时回拨那一小时的字典序与真实时间序
#     不一致，`<` 守卫至少保证本轮目录不会被自己删掉；
#   - 真被删掉的那一轮随后写不出 .code → 它按 fail-closed 判成失败：假红，不是假绿。
KEEP_RUNS=5
ls -1d "$BASE_DIR"/*/ 2>/dev/null | LC_ALL=C sort -r | tail -n +$((KEEP_RUNS + 1)) |
  while IFS= read -r old; do
    name="$(basename "$old")"
    LC_ALL=C [ "$name" \< "$RUN_ID" ] || continue
    alive="$(cat "$old/pid" 2>/dev/null || true)"
    if [ -n "$alive" ] && kill -0 "$alive" 2>/dev/null; then continue; fi
    rm -rf "$old"
  done || true

# 亚秒级计时只给机器读的报告用（`WING_TEST_REPORT=<path>`，见 scripts/bench_tests.py）：
# bash 3.2 没有 EPOCHREALTIME，一次取时要 fork 一个小工具，日常跑没必要为此付费。
# 人看的 `用时 Ns` 永远是整秒（`$SECONDS`），与今天的输出逐字一致。
REPORT="${WING_TEST_REPORT:-}"
now_ms() { python3 -c 'import time; print(int(time.time() * 1000))'; }
# 取毫秒要 fork 一个小工具；只有一个裸 `uv run python` 的环境里 python3 可能不存在。
# 与其让 `$(( ))` 报算术错、报告静默缺失，不如显式关掉它（下游会退回整秒解析）。
if [ -n "$REPORT" ] && ! command -v python3 >/dev/null 2>&1; then
  echo "⚠ WING_TEST_REPORT 被忽略：找不到 python3（毫秒计时要用它）。" >&2
  REPORT=""
fi

START=$SECONDS
PIDS=()
for i in "${!LABELS[@]}"; do
  label="${LABELS[$i]}"
  cmd="${CMDS[$i]}"
  log="$LOG_DIR/${label}.log"
  printf '▶ %-6s %s（日志：%s）\n' "$label" "$cmd" "$log"
  if [ "$SERIAL" = "1" ]; then
    t0=$SECONDS
    [ -n "$REPORT" ] && t0_ms=$(now_ms)
    eval "$cmd" >"$log" 2>&1
    echo "$?" >"$LOG_DIR/${label}.code"
    echo "$((SECONDS - t0))" >"$LOG_DIR/${label}.dur"
    [ -n "$REPORT" ] && echo "$(( $(now_ms) - t0_ms ))" >"$LOG_DIR/${label}.ms"
  else
    (
      t0=$SECONDS
      [ -n "$REPORT" ] && t0_ms=$(now_ms)
      eval "$cmd" >"$log" 2>&1
      echo "$?" >"$LOG_DIR/${label}.code"
      echo "$((SECONDS - t0))" >"$LOG_DIR/${label}.dur"
      [ -n "$REPORT" ] && echo "$(( $(now_ms) - t0_ms ))" >"$LOG_DIR/${label}.ms"
    ) &
    PIDS+=("$!")
  fi
done
if [ "$SERIAL" != "1" ]; then
  for pid in "${PIDS[@]}"; do
    wait "$pid"
  done
fi
WALL=$((SECONDS - START))

read_nonnegative_integer() {
  local path="$1" maximum="$2" value
  if [ ! -f "$path" ]; then
    echo 0
    return
  fi
  value=$(cat "$path")
  if [[ "$value" =~ ^(0|[1-9][0-9]*)$ ]] && [ "${#value}" -le "${#maximum}" ] && \
    { [ "${#value}" -lt "${#maximum}" ] || [[ "$value" < "$maximum" || "$value" = "$maximum" ]]; } && \
    printf '%s\n' "$value" | cmp -s - "$path"; then
    echo "$value"
  else
    echo 0
  fi
}

CODES=()
DURS=()
CODE_REASONS=()
for i in "${!LABELS[@]}"; do
  label="${LABELS[$i]}"
  code_path="$LOG_DIR/${label}.code"
  if [ ! -f "$code_path" ]; then
    # 本轮没写出 .code：极端并发下被别的轮次清掉，或本轮没跑完（被超时杀掉）。
    # 按失败记（fail-closed）：宁可假红，不能假绿。与「跑完但失败」区分开报。
    code=1
    reason="本轮未写出 .code"
  else
    code=$(cat "$code_path")
    reason=""
    if ! [[ "$code" =~ ^(0|[1-9][0-9]{0,2})$ ]] || [ "$code" -gt 255 ] || \
      ! printf '%s\n' "$code" | cmp -s - "$code_path"; then
      code=1
      reason="本轮 .code 无效"
    fi
  fi
  dur=$(read_nonnegative_integer "$LOG_DIR/${label}.dur" 86400)
  CODES+=("$code")
  DURS+=("$dur")
  CODE_REASONS+=("$reason")
  if [ -z "$reason" ] && [ "$code" -eq 0 ]; then
    printf '  └ %-6s 完成，用时 %ss\n' "$label" "$dur"
  elif [ -n "$reason" ]; then
    printf '  └ %-6s 失败（%s），用时 %ss\n' "$label" "$reason" "$dur"
  else
    printf '  └ %-6s 失败（exit=%s），用时 %ss\n' "$label" "$code" "$dur"
  fi
done

# ── 从日志里提取一句统计 ─────────────────────────────────────
# 优先级：pytest 汇总行 → cargo test result 求和 → 检查类工具的 ✅/❌ 清单
stats_of() {
  local log="$1" line
  line=$(grep -E '^=+ .*(passed|failed|error|no tests ran)' "$log" 2>/dev/null | tail -1)
  if [ -n "$line" ]; then
    echo "$line" | sed -e 's/^=*//' -e 's/=*$//' -e 's/^ *//' -e 's/ *$//'
    return
  fi
  if grep -q '^test result:' "$log" 2>/dev/null; then
    awk '
      /^test result:/ {
        n++
        for (i = 1; i <= NF; i++) {
          if ($i == "passed;") p += $(i - 1)
          if ($i == "failed;") f += $(i - 1)
          if ($i == "ignored;") g += $(i - 1)
        }
      }
      END { printf "%d passed, %d failed, %d ignored (%d suites)", p, f, g, n }
    ' "$log"
    return
  fi
  grep -E '^(✅|❌) ' "$log" 2>/dev/null |
    sed -e 's/^✅ *//' -e 's/^❌ *//' -e 's/ *passed$//' -e 's/ *failed$//' |
    paste -sd '、' -
}

FAILED=()
for i in "${!LABELS[@]}"; do
  if [ "${CODES[$i]}" -ne 0 ]; then
    FAILED+=("${LABELS[$i]}")
  fi
done
FAILED_STR=""
if [ "${#FAILED[@]}" -gt 0 ]; then
  FAILED_STR=$(printf '%s、' "${FAILED[@]}")
  FAILED_STR="${FAILED_STR%、}"
fi

# ── 失败详情（排在结论之前：结论必须永远在最后）──────────────────
for i in "${!LABELS[@]}"; do
  label="${LABELS[$i]}"
  [ "${CODES[$i]}" -eq 0 ] && continue
  log="$LOG_DIR/${label}.log"
  echo ""
  if [ -n "${CODE_REASONS[$i]}" ]; then
    echo "───── ${label} 失败详情（${CODE_REASONS[$i]}，按失败记）完整日志：$log ─────"
  else
    echo "───── ${label} 失败详情（exit=${CODES[$i]}）完整日志：$log ─────"
  fi
  # 走这一支时 run 目录往往已经跟着没了（`.code` 缺失的主因就是它）：与其 `tail` 一个
  # 不存在的文件、往 stderr 抛一条打不开的错误，不如把这件事直接说出来。
  if [ ! -f "$log" ]; then
    echo "本轮日志文件也不存在：${log}（run 目录已被清掉 / 本轮没跑完）"
    echo "───── ${label} 详情结束 ─────"
    continue
  fi
  summary_lines=$(grep -E '^(FAILED|ERROR) ' "$log" 2>/dev/null | head -20)
  if [ -n "$summary_lines" ]; then
    echo "失败用例："
    echo "$summary_lines"
    echo ""
  fi
  echo "最后 100 行输出："
  tail -100 "$log"
  echo "───── ${label} 详情结束 ─────"
done

# ── 结论块（最后一段，永远包含逐组状态与一句话结论）──────────────
echo ""
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
# 本轮现场落点：被超时杀掉的那一轮也能一眼认领（其余几行是给结论的，这一行是给
# 「这份日志到底是不是我这一轮的」这个问题的）。
echo "本轮日志：$LOG_DIR"
if [ "${#FAILED[@]}" -eq 0 ]; then
  printf '✅ make %s 全部通过（%d 组，总用时 %ss）\n' "$MODE" "${#LABELS[@]}" "$WALL"
else
  printf '❌ make %s 失败：%d/%d 组未通过（%s，总用时 %ss）\n' \
    "$MODE" "${#FAILED[@]}" "${#LABELS[@]}" "$FAILED_STR" "$WALL"
fi
for i in "${!LABELS[@]}"; do
  label="${LABELS[$i]}"
  stat=$(stats_of "$LOG_DIR/${label}.log")
  if [ -z "${CODE_REASONS[$i]}" ] && [ "${CODES[$i]}" -eq 0 ]; then
    icon="✅"
    note=""
  elif [ -n "${CODE_REASONS[$i]}" ]; then
    icon="❌"
    note="  ← ${CODE_REASONS[$i]}：可能被并发运行清掉 / 本轮没跑完"
  else
    icon="❌"
    note="  ← 详情见上方"
  fi
  printf '  %s %-6s %4ss  %s%s\n' "$icon" "$label" "${DURS[$i]}" "$stat" "$note"
done

# 机器读的报告（可选）：逐组的**毫秒**耗时 + 退出码 + 统计行。
# 消费者只有一个——scripts/bench_tests.py（提速的前后对比），而它只读这几项；
# 契约就收窄到被读的部分，别让写下不读的字段自成一套规格（`bench_tests.py --selftest`
# 钉住形状）。终端里那几行给人读、精度只有整秒，正是这份报告存在的理由。
write_report() {
  [ -n "$REPORT" ] || return 0
  {
    printf '{\n  "groups": [\n'
    for i in "${!LABELS[@]}"; do
      label="${LABELS[$i]}"
      ms=$(read_nonnegative_integer "$LOG_DIR/${label}.ms" 86400000)
      stat=$(stats_of "$LOG_DIR/${label}.log" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')
      printf '    {"label": "%s", "code": %s, "ms": %s, "stat": "%s"}%s\n' \
        "$label" "${CODES[$i]}" "$ms" "$stat" \
        "$([ "$i" -lt "$(( ${#LABELS[@]} - 1 ))" ] && echo ,)"
    done
    printf '  ]\n}\n'
  } >"$REPORT"
}

if [ "${#FAILED[@]}" -eq 0 ]; then
  echo "✅ 结论：make $MODE 全部通过，无需重跑。"
  echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
  write_report
  exit 0
fi
echo "❌ 结论：make $MODE 失败于：${FAILED_STR}（详情见上方）——修复后重跑，已通过的组无需单独重跑。"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
write_report
exit 1
