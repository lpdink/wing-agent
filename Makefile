.PHONY: check check-python check-rust test test-python test-python-cov test-python-html test-eventbus-scale test-rust test-rust-cov test-rust-html test-probe test-probe-cov test-probe-cov-html fmt fmt-python fmt-rust fmt-check fmt-check-python fmt-check-rust export-cov-python patch-cov-python patch-cov-python-json patch-cov-rust run install gateway demo capacity capacity-selftest

# ── 演示素材 ──────────────────────────────────────────────────

# 真 TUI + 假 Provider（剧本）的确定性回放：tmux 抓真彩屏幕 → asciinema cast →
# 渲染后发布到 readme-assets 这个 rolling release（URL 不变；速度演示那 4 张要单独
# 跑）。cast 与静态图落在 target/demo/。
demo:
	uv run python scripts/demo/record.py --release

# ── 容量阶梯扫描（手工、单机串行）───────────────────────────
# 阶梯扫描 N 个并发活跃会话，采网关侧 CPU / RSS / fd / 投递延迟。读数是机器相关的，
# 因此只做手工测量。
# fd 软限先抬（每个会话约 4 个 fd）：抬不动时 run.py 会带可行动的错误退出，
# 而不是跑到一半 EMFILE 后产出一张好看的空表。
# 参数默认值只有一处（cli.py / shapes.py），旗标一律经 CAPACITY_ARGS 透传，
# 例如 CAPACITY_ARGS="--levels 1,10,50 --dwell 5 --subscribers per-shard --json"。
CAPACITY_ARGS ?=

capacity:
	@ulimit -n $${CAPACITY_NOFILE:-8192} 2>/dev/null || true; \
	uv run python scripts/capacity/run.py $(CAPACITY_ARGS)

capacity-selftest:
	uv run python scripts/capacity/run.py --selftest

# 独立 CI 规模门禁检查每事件成本的相对增长与总线订阅者基数。
test-eventbus-scale:
	uv run python scripts/capacity/microbench.py --selftest
	uv run python scripts/capacity/microbench.py --case eventbus --check

# 只在这项工作流回归中使用 Node，常规 Python/Rust 检查无需安装它。
.PHONY: test-wing-review
test-wing-review:
	node --test scripts/ci/wing_review.test.mjs

run:
	cargo run

# 装进用户当下在用的环境。假设：PATH 上有 pip，且 ~/.cargo/bin 在 PATH 上。
# uv 管理的 .venv 不带 pip——那个环境走 uv sync，不是这个入口。
install:
	@command -v pip >/dev/null 2>&1 || { echo "make install: pip not found on PATH; this target installs into your active environment (for a uv-managed venv use uv sync)"; exit 1; }
	pip install libs/core
	cargo install --path crates/wing --locked
	@echo "installed: wing-gateway=$$(command -v wing-gateway || echo MISSING-on-PATH) wing=$$(command -v wing || echo MISSING-on-PATH)"

# ── 统一入口（Python + Rust + Go）─────────────────────────────────

# 职责划分：`check` 只跑静态检查、`test` 只跑测试 —— 两者不重合，可以放心连跑
# （同一件事不会被跑两遍；组清单见 scripts/collect_output.sh）。
check:
	bash scripts/collect_output.sh check

fmt: fmt-python fmt-rust fmt-go

# 与 CI 的格式门禁等价（Ruff format check + cargo fmt --check + gofmt），供 pre-commit 快速拦截
fmt-check: fmt-check-python fmt-check-rust fmt-check-go

# 只跑测试，不做静态检查（与 `check` 不重合）。
test:
	bash scripts/collect_output.sh test

# ── Python ────────────────────────────────────────────────────

gateway:
	uv run wing-gateway

# 单独运行 Python 单测时默认使用 min(8, 核数) 个 worker。
# `--dist loadfile` 把**整文件**派给一个 worker，所以墙钟 ≈ max(总工作量 / n, 最长
# 单文件)：12 核本机实测全套 ≈14s 工作量、最长单文件 ≈2s——n=8 已贴到「最长单文件」
# 那条下界，再加 worker 只多付每进程的启动与导入开销。xdist 每个 worker 是独立进程，
# 只看本文件内的状态；跨文件的时序耦合由 `--dist loadfile` 挡掉。
#
# `make test` 默认四组并行。Python、Rust、Go 单测各取一份 CPU 预算，
# Python 和 Go probe 共用一组，依次运行，worker 数由 PROBE_WORKERS 控制。
# `scripts/collect_output.sh` 计算预算，Make 读取 WING_TEST_BUDGET_PYTEST 设置单测并行度。
PYTEST_WORKERS ?= $(shell n=$$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4); if [ -n "$(WING_TEST_SERIAL)" ] && [ "$(WING_TEST_SERIAL)" != "0" ]; then echo 1; elif [ -n "$(WING_TEST_BUDGET_PYTEST)" ]; then echo $(WING_TEST_BUDGET_PYTEST); elif [ "$$n" -gt 8 ]; then echo 8; else echo $$n; fi)
PYTEST_WORKER_ARGS = $(if $(filter 1,$(PYTEST_WORKERS)),,--dist loadfile -n $(PYTEST_WORKERS))

# 本地日常：不带覆盖率（`--cov` 让同一套用例多花 ~10s）。覆盖率数据只有 CI 的
# patch 门禁与 PR 评论要，走 test-python-cov。
#
# `libs/wing_hooks` 也在门禁里，但**独立进程**跑：它是独立包（不在 uv workspace
# 成员里），hook 与 core 的事件/序列化边界强耦合——不纳入就会在 core 改动打挂它时
# 无人发现；而它与 core 同进程会互相污染全局 EventBus / hooks 注册表（见
# libs/wing_hooks/tests/conftest.py）。
test-python:
	uv run pytest libs/wing_hooks/tests/ $(PYTEST_WORKER_ARGS)
	uv run pytest libs/core/tests/ libs/wing-sdk/tests/ scripts/tests/ $(PYTEST_WORKER_ARGS)

test-python-cov:
	uv run pytest libs/wing_hooks/tests/ --cov --cov-report= $(PYTEST_WORKER_ARGS)
	uv run pytest libs/core/tests/ libs/wing-sdk/tests/ scripts/tests/ --cov --cov-append \
		$(PYTEST_WORKER_ARGS)

# 覆盖率 HTML 报告（本地排查用；总量口径见 pyproject 的 [tool.coverage.*] ——
# 总量只作参考，PR 门禁是增量覆盖率：make patch-cov-python）
test-python-html:
	uv run pytest libs/wing_hooks/tests/ --cov --cov-report= $(PYTEST_WORKER_ARGS)
	uv run pytest libs/core/tests/ libs/wing-sdk/tests/ scripts/tests/ --cov --cov-append \
		--cov-report=term-missing --cov-report=html:target/coverage-python \
		$(PYTEST_WORKER_ARGS)

# 确定性集成测试（假 Provider + 临时 WING_HOME，离线、无外部 API key）。
# 场景见 libs/wing-probe/scenarios/。
#
# xdist 按文件派发（--dist loadfile），worker 默认取 1.5×核数且上限 32。
# 用 PROBE_WORKERS 覆盖。
# WING_TEST_SERIAL=1（排查并发干扰的逃生舱）也归串行——只关组间并行等于没关。
# 解析成 1 时不传 -n/--dist：逃生舱要的是原样的串行，不是"xdist 里只开一个 worker"。
PROBE_WORKERS ?= $(shell if [ -n "$(WING_TEST_SERIAL)" ] && [ "$(WING_TEST_SERIAL)" != "0" ]; then echo 1; else n=$$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4); w=$$((n + n / 2)); [ "$$w" -gt 32 ] && w=32; echo $$w; fi)
PROBE_WORKER_ARGS = $(if $(filter 1,$(PROBE_WORKERS)),,--dist loadfile -n $(PROBE_WORKERS))

# probe 的 pytest 命令行：`test-probe` 与 `test-probe-cov` **共用这一份**——采集链路
# 必须跑与门禁完全相同的场景集与并行度，否则两份读数没有可比性。
PROBE_PYTEST_ARGS = libs/wing-probe/ --timeout=120 $(PROBE_WORKER_ARGS)
PROBE_WING_TARGET := $(CURDIR)/target
PROBE_WING_BIN := $(PROBE_WING_TARGET)/debug/wing
# 即使调用方导出了试用中的 Go 二进制路径，全量 Python 场景及其覆盖率仍使用本树的网关。
PYTHON_PROBE_ENV = WING_BIN="$(PROBE_WING_BIN)" WING_GATEWAY_BIN="$(CURDIR)/.venv/bin/wing-gateway"

.PHONY: build-probe-wing
build-probe-wing:
	cargo build --locked -p wing --bin wing --target-dir "$(PROBE_WING_TARGET)"
	@test -x "$(PROBE_WING_BIN)" || { echo "Missing probe CLI: $(PROBE_WING_BIN)" >&2; exit 1; }

test-probe test-probe-cov test-probe-cov-html: build-probe-wing

test-probe:
	@echo '[wing-probe] Python'
	$(PYTHON_PROBE_ENV) uv run pytest $(PROBE_PYTEST_ARGS)

# 集成覆盖率：采集 probe 运行期间的网关（wing）和客户端/远程工具宿主（wing_sdk）。
# 数据独立于单测覆盖率。采集链路见
# scripts/ci/probe_coverage.py：引导脚本 + 刷盘信号 + combine → coverage-probe.json。
# 场景红的 run 也照样导出（覆盖率最需要看的正是"红在哪"）。
test-probe-cov:
	$(PYTHON_PROBE_ENV) uv run python scripts/ci/probe_coverage.py \
		--out-json coverage-probe.json $(PROBE_PYTEST_ARGS)

# 同上的 HTML 报告（本地排查用：哪个网关路径没被场景碰到）→ target/coverage-probe/
test-probe-cov-html:
	$(PYTHON_PROBE_ENV) uv run python scripts/ci/probe_coverage.py \
		--out-json coverage-probe.json --html target/coverage-probe $(PROBE_PYTEST_ARGS)

# 注释块门禁（`scripts/ci/comment_budget.py`）挂在 check-python 里：脚本纯 stdlib（用 python3 直跑，
# 与 ci.yml 里 patch_coverage 自检同一调用方式）、扫的是 Python + Rust 两种源文件；CI 的 Python Check
# 跑的就是这条 make，故两种语言都在 PR 检查里。
check-python:
	@RUFF_FAILED=0; RUFF_FMT_FAILED=0; TY_FAILED=0; VULTURE_FAILED=0; COMMENT_FAILED=0; SELFTEST_FAILED=0; \
	echo "🔍 Running ruff..."; \
	if ! uv run ruff check libs/ scripts/; then RUFF_FAILED=1; echo "❌ ruff failed"; else echo "✅ ruff passed"; fi; \
	echo ""; \
	echo "🔍 Running ruff format check..."; \
	if ! uv run ruff format --check libs/ scripts/; then RUFF_FMT_FAILED=1; echo "❌ ruff format failed"; else echo "✅ ruff format passed"; fi; \
	echo ""; \
	echo "🔍 Running ty..."; \
	if ! uv run ty check libs; then TY_FAILED=1; echo "❌ ty failed"; else echo "✅ ty passed"; fi; \
	echo ""; \
	echo "🔍 Running vulture..."; \
	if ! uv run vulture; then VULTURE_FAILED=1; echo "❌ vulture failed"; else echo "✅ vulture passed"; fi; \
	echo ""; \
	echo "🔍 Running comment budget..."; \
	if ! python3 scripts/ci/comment_budget.py; then COMMENT_FAILED=1; echo "❌ comment budget failed"; else echo "✅ comment budget passed"; fi; \
	echo ""; \
	echo "🔍 Running script selftests..."; \
	if ! uv run python scripts/test_rust_parallel.py --selftest; then SELFTEST_FAILED=1; echo "❌ rust pool selftest failed"; else echo "✅ rust pool selftest passed"; fi; \
	if ! uv run python scripts/bench_tests.py --selftest; then SELFTEST_FAILED=1; echo "❌ bench selftest failed"; else echo "✅ bench selftest passed"; fi; \
	if ! uv run pytest -q scripts/perf/test_tui_measurement.py; then SELFTEST_FAILED=1; echo "❌ TUI measurement selftest failed"; else echo "✅ TUI measurement selftest passed"; fi; \
	if ! python3 scripts/ci/comment_budget.py --selftest; then SELFTEST_FAILED=1; echo "❌ comment budget selftest failed"; else echo "✅ comment budget selftest passed"; fi; \
	echo ""; \
	if [ $$RUFF_FAILED -eq 1 ] || [ $$RUFF_FMT_FAILED -eq 1 ] || [ $$TY_FAILED -eq 1 ] || [ $$VULTURE_FAILED -eq 1 ] || [ $$COMMENT_FAILED -eq 1 ] || [ $$SELFTEST_FAILED -eq 1 ]; then \
		echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"; \
		echo "❌ Python check failed"; \
		exit 1; \
	fi

fmt-python:
	uv run ruff format libs/ scripts/

fmt-check-python:
	uv run ruff format --check libs/ scripts/

# ── Rust ──────────────────────────────────────────────────────

# clippy 带 --all-targets：默认目标集不含 benches / examples / 集成测试，
# 少了它这些目标会无声腐烂（曾经的实例：benches 里 CellContext 缺字段，
# 编译不过却谁也不知道）。代价是这几个目标也在门禁里编译一遍。
check-rust:
	@echo "🔍 Running cargo fmt..."; \
	cargo fmt --check || { echo "❌ cargo fmt failed"; exit 1; }; \
	echo "✅ cargo fmt passed"; \
	echo ""; \
	echo "🔍 Running cargo clippy (--all-targets)..."; \
	cargo clippy --all-targets --quiet -- -D warnings 2>&1 || { echo "❌ cargo clippy failed"; exit 1; }; \
	echo "✅ cargo clippy passed"

fmt-rust:
	cargo fmt

fmt-check-rust:
	cargo fmt --check

# ── 增量（patch）覆盖率门禁 ──────────────────────────────────────
# Python、Rust、Go 分别在各自的 CI job 判定 PR 增量覆盖率。
# Python 和 Rust 另有 PR 评论，Go 的 profile 和判定 JSON 由 CI 单独归档。
# 阈值与基线在此声明，被门禁与 PR 评论共同读取（scripts/ci/*.py 按变量名解析）。
#
# 依据（2026-10）：总量行级 ~92%（Rust）/ 合并语句+分支 96%（Python），增量门禁
# 取 90% —— 定位是「防倒退」：给代码搬家（重构）与平台分支留出余量，同时挡住
# 整块新代码裸奔。总量覆盖率不再做门禁，只进 PR 评论做参考。
#
# `?=` 允许本地/CI 用环境变量覆盖：CI 传 PATCH_BASE=origin/<目标分支> 与目标分支
# 的 merge-base 对齐；本地默认 origin/develop-v2（先提交再判——diff 只看提交，不看
# 工作区）。演练门禁失败：PATCH_COV_MIN=99 make patch-cov-python。
PATCH_COV_MIN ?= 90.0
PATCH_BASE ?= origin/develop-v2

# Python CI 复用本次导出的 JSON，本地入口先由 .coverage 导出。
export-cov-python:
	uv run coverage json -o coverage-python.json --fail-under=0

.PHONY: require-python-coverage-json
require-python-coverage-json:
	@test -f coverage-python.json || { \
		printf '%s\n' 'coverage-python.json is missing. Run make export-cov-python first.' >&2; \
		exit 1; \
	}

patch-cov-python: export-cov-python
patch-cov-python-json: require-python-coverage-json
patch-cov-python patch-cov-python-json:
	python3 scripts/ci/patch_coverage.py --lang python \
		--coverage coverage-python.json --base $(PATCH_BASE) \
		--min $(PATCH_COV_MIN) --out-json patch-python.json

# 增量覆盖率门禁（Rust）：先由既有 profraw 出 LCOV（不重跑测试），再判定。
# 前提：最近一次 `make test-rust-cov` 的插桩产物还在（target/llvm-cov-target/）。
patch-cov-rust:
	cargo llvm-cov report --lcov --output-path coverage-rust.lcov
	python3 scripts/ci/patch_coverage.py --lang rust \
		--coverage coverage-rust.lcov --base $(PATCH_BASE) \
		--min $(PATCH_COV_MIN) --out-json patch-rust.json

# Rust 测试：普通构建。本地默认走这条。
#
# 跨二进制并行（`scripts/test_rust_parallel.py`）：cargo 逐个跑测试二进制（只有套件
# 内部才多线程），55 个套件的耗时直接相加，而其中一半以上的工作量压在 `wing` 的 lib
# 单测一个套件里。脚本复用 `--no-run` 的产物自己铺开：套件的 libtest 线程数 = 它的
# 用例份额 × 核数（下界 2），同时在跑的二进制数 = 核数，最长先跑，doctests 与池子并行。
# RUST_TEST_ARGS 覆盖"本池子认为自己独占几个核"（`--cores <N>`），排查并发干扰时用
# （用 `WING_TEST_SERIAL=1 make test` 让四组依次运行）。规则的离线自检：
# `uv run python scripts/test_rust_parallel.py --selftest`。
#
# 插桩构建会额外产出一整套 target/llvm-cov-target，并且与普通构建的产物互不通用
# （见下面 test-rust-cov）——本地日常测试不需要为覆盖率付这个代价，覆盖率交给 CI 跑。
RUST_TEST_ARGS ?=
test-rust:
	uv run python scripts/test_rust_parallel.py $(RUST_TEST_ARGS)

# Rust 测试（插桩构建；覆盖率产物供上面的增量门禁与 PR 评论复用）。
# 本地只在需要复现覆盖率问题时才跑；CI 的 rust-check job 走这条。
#
# - cargo-llvm-cov 是 cargo 子命令、不在 Cargo.toml 依赖里：缺失时硬失败 + 安装指引，
#   不静默退化成裸 `cargo test` —— 那样「跑过了」而门禁没有数据。
# - doctests 单独一条：cargo-llvm-cov 的 --doctests 依赖 nightly 的 -Z unstable-options，
#   stable 上不可用；分开跑保持与 `cargo test` 相同的目标覆盖面。
# - 插桩构建（RUSTFLAGS 带 -C instrument-coverage）与普通构建在 target 里是两套产物：
#   刚跑过裸 `cargo test` 再跑本命令会整树重编译（反之亦然）。
test-rust-cov:
	@command -v cargo-llvm-cov >/dev/null 2>&1 || { \
		echo "❌ cargo-llvm-cov not found — the Rust coverage tooling needs it."; \
		echo "   Install:"; \
		echo "     cargo install cargo-llvm-cov --locked"; \
		echo "     rustup component add llvm-tools-preview"; \
		exit 1; \
	}
	cargo llvm-cov --workspace
	cargo test --workspace --doc

# 覆盖率 HTML 报告（本地排查用）
test-rust-html:
	cargo llvm-cov --workspace --html --output-dir target/coverage-rust

# ── 可选 Go Gateway ─────────────────────────────────────────────

.PHONY: build-go fmt-go fmt-check-go check-go require-go-test-deps \
        test-go test-go-cov patch-cov-go test-go-race bench-go \
        test-probe-go test-probe-go-full test-probe-python-contract

GO ?= go
GOFMT ?= gofmt
STATICCHECK_VERSION := v0.8.2
# go -C 改变工作目录。命令行传入的相对路径也按仓库根解析，保留目录名里的空格。
GO_OUT := $(CURDIR)/target/go
ifeq ($(filter /%,$(firstword $(GO_OUT))),)
override GO_OUT := $(CURDIR)/$(GO_OUT)
endif
GO_GATEWAY := $(GO_OUT)/wing-gateway
GO_GATEWAY_VERSION ?= $(shell git describe --tags --always)
GO_GATEWAY_COMMIT ?= $(shell git rev-parse HEAD | cut -c1-7)
GO_GATEWAY_LDFLAGS = -ldflags '-X main.version=$(GO_GATEWAY_VERSION) -X main.commit=$(GO_GATEWAY_COMMIT)'

build-go:
	mkdir -p "$(GO_OUT)"
	CGO_ENABLED=0 $(GO) -C gateway build -mod=readonly -trimpath $(GO_GATEWAY_LDFLAGS) \
		-o "$(GO_GATEWAY)" ./cmd/wing-gateway

fmt-go:
	$(GOFMT) -w gateway

fmt-check-go:
	@files=$$($(GOFMT) -l gateway) || exit $$?; \
	if [ -n "$$files" ]; then printf '%s\n' "$$files"; exit 1; fi

check-go: fmt-check-go
	$(GO) -C gateway mod tidy -diff
	$(GO) -C gateway mod verify
	$(GO) -C gateway vet -mod=readonly ./...
	$(GO) -C gateway run honnef.co/go/tools/cmd/staticcheck@$(STATICCHECK_VERSION) ./...

GO_TEST_ARGS ?=
GO_TEST_PACKAGES ?= ./...
WING_TEST_PYTHON ?= $(CURDIR)/.venv/bin/python
GO_TEST = WING_TEST_PYTHON="$(WING_TEST_PYTHON)" $(GO) -C gateway test -mod=readonly

# 两项对照测试缺依赖会跳过，先让缺失在本地和 CI 都可见。
require-go-test-deps:
	@command -v rg >/dev/null || { echo "Go tests require ripgrep (rg)" >&2; exit 1; }
	@"$(WING_TEST_PYTHON)" -c 'import sys; sys.exit(sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 12))' || \
		{ echo "Set WING_TEST_PYTHON to the absolute path of CPython 3.12" >&2; exit 1; }

test-go test-go-cov test-go-race: require-go-test-deps

test-go:
	$(GO_TEST) $(GO_TEST_PACKAGES) $(GO_TEST_ARGS)

test-go-race:
	CGO_ENABLED=1 $(GO_TEST) -race $(GO_TEST_PACKAGES) $(GO_TEST_ARGS)

GO_COVER_PROFILE = $(GO_OUT)/coverage-go.out
test-go-cov:
	mkdir -p "$(GO_OUT)"
	$(GO_TEST) -coverprofile="$(GO_COVER_PROFILE)" $(GO_TEST_PACKAGES) $(GO_TEST_ARGS)

patch-cov-go:
	python3 scripts/ci/patch_coverage.py --lang go \
		--coverage "$(GO_COVER_PROFILE)" --base "$(PATCH_BASE)" \
		--min "$(PATCH_COV_MIN)" --out-json "$(GO_OUT)/patch-go.json"

# 例如 make bench-go GO_BENCH=Session GO_BENCH_COUNT=10 GO_OUT=/tmp/before
GO_BENCH ?= .
GO_BENCH_COUNT ?= 5
# 命令行赋值默认递归展开。原样导出正则，避免 Make 把 $/、$| 等当作变量。
override GO_BENCH := $(value GO_BENCH)
export GO_BENCH GO_BENCH_COUNT
bench-go:
	mkdir -p "$(GO_OUT)"
	@set -e; { \
		git rev-parse HEAD; git describe --always --dirty; $(GO) -C gateway version; \
		shasum -a 256 "$$($(GO) -C gateway env GOROOT)/bin/go" "$$($(GO) -C gateway env GOTOOLDIR)/compile"; \
		printf 'packages=%s bench=%s count=%s GOMAXPROCS=%s\n' "$(GO_TEST_PACKAGES)" "$$GO_BENCH" "$$GO_BENCH_COUNT" "$$GOMAXPROCS"; \
	} > "$(GO_OUT)/bench-go-meta.txt"
	@out="$(GO_OUT)/bench-go.txt"; \
	$(GO) -C gateway test -mod=readonly -run '^$$' -bench "$$GO_BENCH" -benchmem -count "$$GO_BENCH_COUNT" \
		$(GO_TEST_PACKAGES) > "$$out" 2>&1 || { cat "$$out"; exit 1; }; \
	cat "$$out"; \
	grep -Eq '^Benchmark[^[:space:]]*[[:space:]]+[1-9][0-9]*[[:space:]]+' "$$out" || \
		{ echo "No Go benchmark samples for $$GO_BENCH" >&2; exit 1; }

GO_PROBE_ARGS ?=
# 只在本地显式筛选用例或仅收集时关闭全量节点核验。
GO_PROBE_STRICT ?= 1
go_probe_report = $(if $(filter 0,$(GO_PROBE_STRICT)),,--execution-report "$(GO_OUT)/probe-$(1)-execution.json")
GO_PROBE_PYTEST_ARGS = --timeout=120 $(PROBE_WORKER_ARGS) $(GO_PROBE_ARGS)
GO_PROBE_RUN = WING_BIN="$(PROBE_WING_BIN)" uv run python scripts/ci/go_probe.py

test-probe-go test-probe-go-full: build-go build-probe-wing
test-probe-python-contract: build-probe-wing

test-probe-go:
	@echo '[wing-probe] Go'
	python3 scripts/ci/go_probe.py --selftest
	$(GO_PROBE_RUN) go --go "$(GO)" --binary "$(GO_GATEWAY)" $(call go_probe_report,go) -- $(GO_PROBE_PYTEST_ARGS)

test-probe-go-full:
	$(GO_PROBE_RUN) go-full --go "$(GO)" --binary "$(GO_GATEWAY)" $(call go_probe_report,go-full) -- $(GO_PROBE_PYTEST_ARGS)

test-probe-python-contract:
	$(GO_PROBE_RUN) python $(call go_probe_report,python) -- $(GO_PROBE_PYTEST_ARGS)
