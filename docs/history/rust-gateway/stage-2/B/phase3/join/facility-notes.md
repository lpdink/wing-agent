> 来源 `T/B/phase3/join/README.md`，原件第 1–28 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B third-stage acceptance fixtures

Use a fresh fixture directory for replays. Run commands from the checkout of the exact product SHA. Isolated invocations only create their own private HOME, WING_HOME, session roots, loopback and PIDs. The wrapper clears Linux capabilities and orchestration identity. Commands use locked, offline Cargo with jobs 2.

```text
START=561420da5f8169442d797e7aaa53b6e5924cf6f5
PRODUCT=bdff78c9271d00ce4ab7fd4c47e0077d7cac7f7f
PY=3969411147d84ad89946a90a1cc1a3e16a94dc95
R0=a97bd697550c1f79ef5fb9ee933c834252755772
P=〔本地路径〕
mkdir -p "$E"/{bin,logs,home,wing,sessions,tmp,py-src,stock-base-src,resume,isolation/python}
git archive "$PY" uv.lock libs/core/wing libs/wing-sdk libs/wing-probe | tar -x -C "$E/py-src"
git archive "$PY" uv.lock libs/core/wing | tar -x -C "$E/isolation/python"
git archive "$START" | tar -x -C "$E/stock-base-src"
cc -Wall -Wextra -Werror -shared -fPIC "$E/probe/wire_fault.c" -ldl -o "$E/bin/wire-fault.so"
cc -Wall -Wextra -Werror -shared -fPIC "$E/http-fixture/flow_count.c" -ldl -o "$E/isolation/flow_count.so"
"$E/probe/stock.sh" resume-debug
"$E/probe/stock.sh" handoff-release --release
```

Build the R0 and START stock artifacts from exact Git with the same locked options. Read the executable path from Cargo's compiler-artifact output and copy it before subsequent Cargo calls can replace it. The START release negative control was copied from A's fixed build, and its binary SHA-256 matches A's `release-image.txt`. The original R0 debug binary was carried from the phase 2 fixture. Stable test executables similarly use copies.

- `probe/frame-chunking.sh <locked venv python> <release binary> <unique label> [slow]` executes the original locked PY `libs/wing-probe/scenarios/test_frame_chunking.py`. Mode `slow` selects the single failing baseline node. Default runs the whole file unchanged. The isolated launcher uses A's pinned venv as a read-only dependency source. Source imports and outputs are within the fixture directory. Predetermine the three labels and run each independently. Keep each exit, JUnit, gateway log, HTTP trace, timelines, native disk history and frames. `P -B probe/audit-chunking.py <three result directories>` audits healthy ACK/order, exact fragments and history independently of the test.
- `probe/wire-pool-export.sh resume "$PRODUCT"` exports the exact source and attaches observable gates to hidden test endpoints of the real assembler. `probe/run-resumed-acceptance.sh` runs the actual 256+256 and default Tokio 512 gates, isolated shutdown/cancellation, 529 held HTTP bodies, actual Aside, replacement filters, cross-SID FIFO, raw pre-encode proof and stock errno injections. `probe/rebind_cancel.py` separately verifies cancelled HTTP preparation and physical WS replacement through the same instrumented gateway. For the negative controls export `baseline-gates "$START"` and pass that binary to `overlap.py`, `group_old_only.py`, and `cross_sid.py` without the fixed assertions, so they check the expected negative ordering. Run Python fixture programs through `E/isolated.sh env PYTHONPATH="$PWD/libs/wing-probe:$PWD/libs/wing-sdk" JOIN_LOG_PREFIX=<unique> "$P" -B`.
- `probe/confirmed_tool_cut.py` accepts the instrumented gateway. The gate withholds original owner `assistant_turn` and tool results using a controlled fixture hook, then republish is triggered by the next Provider content. It reads the actual native JSONL produced by normal Glob execution while the prefix commitment waits. All 65 original result publications hit the owner before allowing the prefix to commit, and the next complete Provider batch must publish its distinct tool result once. `probe/raw_pressure.py` observes the actual raw owner backlog while its first valid 4 MiB frame awaits materialization. It demonstrates a known pre-encoding gap and independently verifies the eventual exact WS recycle.
- `probe/large_history.py <stock binary or python> <label> [exact C history path]` seeds named data roots via real create, restarts, checks 50,001 branches, real GET, two complete large replay and refresh payloads, same-SID follow-on events, and physical `send` bytes. Mode `r0` checks negative controls. Using `LD_PRELOAD=.../flow_count.so` and a fresh 16-byte zero file identified by `WIRE_COUNT_PATH` records native B thread creation by name. CPU uses `/proc` user/system tick deltas. The exact C input is `T/C/join/s1-final/replay-boundary/sessions/large-replay/history.jsonl`, SHA checked again after copying to E. `http-fixture/flow_metrics.py <stock binary> <http|ws|fanout> <new label>` covers the phase 2 simultaneous 16-session 96-turn shape.
- `probe/run_a.py --gateway <stock> --output <new directory> --case slow-history --case slow-history-same --case ws-257 --case ws-named-129 --case cold-open` runs the copied frozen A controls without changing their thresholds. Use the same Python wrapper. R0 baseline exit is deliberately nonzero when observed protocol differs.
- `probe/delivery-suites.sh delivery` builds and fixes the package test images, runs all library/entry/docs, produces separate LLVM B library and main reports, and records strict Clippy. `probe/base-regressions.sh` builds an independent test image of the exact START export and checks the scoped unrelated failures. Also run `E/isolated.sh cargo fmt --all --check`, `E/isolated.sh python3 -B scripts/ci/comment_budget.py`, and `git diff --check "$START"..HEAD`.
