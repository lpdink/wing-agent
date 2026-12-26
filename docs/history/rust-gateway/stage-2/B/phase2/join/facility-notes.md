> 来源 `T/B/phase2/join/README.md`，原件第 1–27 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B transport and feed worker acceptance

Execute these commands from the product source root. `E` is this independent fixture checkout. The temporary homes, loopback-only network and test process IDs are local to `E`, and the wrapper removes Linux capabilities and inherited orchestration identity. Build artifacts and logs are outside fixture Git. Use a fresh `E` for a full replay. Script labels distinguish independent standalone samples within one checkout.

```text
START=46676d4a2d53087d87cd69490b6319cbf270fed1
PRODUCT=b1e8efb23912f9467397fe3378376a7bcbdc506d
R0=a97bd697550c1f79ef5fb9ee933c834252755772
PY=3969411147d84ad89946a90a1cc1a3e16a94dc95
P=〔本地路径〕
mkdir -p "$E"/{bin,logs,home,wing,sessions,tmp,main,stock-base-src,stock-r0-src,py-src,isolation/python}
git archive "$START" | tar -x -C "$E/stock-base-src"
git archive "$R0" | tar -x -C "$E/stock-r0-src"
git archive "$PY" uv.lock libs/core/wing libs/wing-sdk libs/wing-probe | tar -x -C "$E/py-src"
git archive "$PY" uv.lock libs/core/wing | tar -x -C "$E/isolation/python"
cc -Werror -Wall -Wextra -shared -fPIC "$E/probe/wire_fault.c" -o "$E/bin/wire-fault.so" -ldl
cc -Werror -Wall -Wextra -shared -fPIC "$E/http-fixture/nss.c" -o "$E/isolation/nss.so" -ldl
cc -Werror -Wall -Wextra -shared -fPIC "$E/http-fixture/thread_count.c" -o "$E/isolation/thread_count.so" -ldl
cc -Werror -Wall -Wextra -shared -fPIC "$E/http-fixture/flow_count.c" -o "$E/isolation/flow_count.so" -ldl
```

Build `E/bin/base` and `E/bin/r0` from the archives with `E/isolated.sh cargo build --offline --locked --bin wing-gateway --message-format=json` inside each corresponding directory. Stock Cargo emits the actual artifact path in the `compiler-artifact` row with `target.kind == ["bin"]` and an `executable`. Copy it immediately to `E/bin/base` or `E/bin/r0` to hold the binary identity. The archived source matches the declared commit. For this delivery the base artifact was built from the clean original worktree before edits. R0 was imported from the preceding HTTP fixture's verified R0 binary. In the clean product tree run `E/probe/stock.sh delivered`, which records the Git SHA and copies the executable from the exact Cargo artifact. Pinned Python dependencies are selected from the local uv cache by the extracted lockfile.

- `E/probe/run-transport.sh` compares the stock R0, base and delivered HTTP binaries with locked PY, and compares the integrated WS reference, delivered and PY. It also exercises named and anonymous R0 controls, synthetic NSS, real OS bind/accept errors and final stock EAGAIN. `E/isolated.sh env LD_PRELOAD="$E/isolation/nss.so" TEST_NSS_HOME="$E/home" "$P" -B "$E/http-fixture/nss_py.py"` checks PY `expanduser` on the same account record. The experimental parser and type-identity logs are in the HTTP executor's folder and excluded from stock passed cases.
- `E/probe/run-flow.sh <label>` invokes legacy and measured stock probes. The measured result arrays are `[native wire threads, native gzip threads, process user ticks, process system ticks]`. `initial` includes startup and the preconfigured subscriptions. `active` is the delta across all 96 real turns. `fanout` uses two subscriptions per SID, one on its dedicated socket and one on a socket with all 16 SIDs. Provider is loopback only. Counts and per-SID message text and completion order are asserted. A separate compressed HTTP history GET follows the active window. `E/isolated.sh "$P" -B E/http-fixture/flow_metrics.py py <http|ws|fanout> <label>` uses the same traffic script with locked PY. Application event counts may differ by runtime. No sample retries after application execution begins.
- `E/probe/run-acceptance.sh <label> "$PRODUCT"` exports the exact tree and adds deterministic gates to the real gateway assembler. The binary retains its default Tokio runtime. It runs all actual CPU holds, cancellation after input acquisition, SIGTERM while the codec alone retains the lock, concurrent settings save publication and actual 128 MiB backlog admission, and 529 real outstanding HTTP responses with session/history/WS checks. The HTTP gzip check uses the actual middleware. `E/bin/delivered` in the transport suite is the independent, uninstrumented binary. The fault shim is loaded only in gateway children and uses the exact product's native thread-creation call site ranges to force `EAGAIN`. Feed mode selects only the cold live encoder's call site.
- `E/probe/run-final.sh` rebuilds the product, copies package test executables, and runs the entire library, `main`, docs, Clippy and separate LLVM instrumentation for B production library and `main.rs`. `E/probe/base-regressions.sh` uses independent archived base/final artifacts for the three exact failing package tests. Use `E/isolated.sh cargo fmt --all --check`, `E/isolated.sh python3 -B scripts/ci/comment_budget.py`, and `git diff --check "$START"..HEAD` for the remaining static gates. All retained results use two Cargo jobs.
