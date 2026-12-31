.PHONY: build run gateway install check test fmt fmt-check demo capacity capacity-selftest
.PHONY: check-python check-rust test-python test-rust test-rust-cov test-rust-html patch-cov-rust
.PHONY: fmt-python fmt-rust fmt-check-python fmt-check-rust test-probe test-probe-cov build-probe-wing

# ── 本树原生二进制 ──────────────────────────────────────────────

WING_TARGET := $(CURDIR)/target
WING_CLI := $(WING_TARGET)/debug/wing

build: build-probe-wing build-go

build-probe-wing:
	cargo build --locked -p wing --bin wing --target-dir "$(WING_TARGET)"
	@test -x "$(WING_CLI)" || { echo "Missing CLI: $(WING_CLI)" >&2; exit 1; }

run: export WING_GATEWAY_CMD ?= $(GO_GATEWAY)
run: build
	"$(WING_CLI)" $(RUN_ARGS)

gateway: build-go
	"$(GO_GATEWAY)" $(GATEWAY_ARGS)

# CLI 装进 Cargo 前缀；网关装到 CLI 冷启动优先查找的 $WING_HOME/bin。
PREFIX ?= $(or $(CARGO_INSTALL_ROOT),$(CARGO_HOME),$(HOME)/.cargo)
WING_HOME ?= $(HOME)/.wing
install: build-go
	cargo install --path crates/wing --locked --root "$(PREFIX)"
	install -d "$(WING_HOME)/bin"
	install -m 755 "$(GO_GATEWAY)" "$(WING_HOME)/bin/wing-gateway"

# ── 开发与测量 ──────────────────────────────────────────────────

PROBE_PROJECT := libs/wing-probe
UV_RUN := uv run --project $(PROBE_PROJECT) --locked
PYTHON := $(UV_RUN) python

DEMO_ARGS ?=
demo: build
	WING_BIN="$(WING_CLI)" WING_GATEWAY_BIN="$(GO_GATEWAY)" $(PYTHON) scripts/demo/record.py $(DEMO_ARGS)

# ── 容量阶梯扫描（手工、单机串行）───────────────────────────
# 阶梯扫描 N 个并发活跃会话，采网关侧 CPU / RSS / fd / 投递延迟。读数是机器相关的，
# 因此只做手工测量。
# fd 软限先抬（每个会话约 4 个 fd）：抬不动时 run.py 会带可行动的错误退出，
# 而不是跑到一半 EMFILE 后产出一张好看的空表。
# 参数默认值只有一处（cli.py / shapes.py），旗标一律经 CAPACITY_ARGS 透传，
# 例如 CAPACITY_ARGS="--levels 1,10,50 --dwell 5 --subscribers per-shard --json"。
CAPACITY_ARGS ?=

capacity: build-go
	@ulimit -n $${CAPACITY_NOFILE:-8192} 2>/dev/null || true; \
	WING_GATEWAY_BIN="$(GO_GATEWAY)" $(PYTHON) scripts/capacity/run.py $(CAPACITY_ARGS)

capacity-selftest: build-go
	WING_GATEWAY_BIN="$(GO_GATEWAY)" $(PYTHON) scripts/capacity/run.py --selftest

# 只在这项工作流回归中使用 Node，常规 Python/Rust 检查无需安装它。
.PHONY: test-wing-review
test-wing-review:
	node --test scripts/ci/wing_review.test.mjs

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

# make test 的 Python、Rust、Go 单测各取一份 CPU 预算，Probe 另按延迟型负载分配。
PYTEST_WORKERS ?= $(shell n=$$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4); if [ -n "$(WING_TEST_SERIAL)" ] && [ "$(WING_TEST_SERIAL)" != "0" ]; then echo 1; elif [ -n "$(WING_TEST_BUDGET_PYTEST)" ]; then echo $(WING_TEST_BUDGET_PYTEST); elif [ "$$n" -gt 8 ]; then echo 8; else echo $$n; fi)
PYTEST_WORKER_ARGS = $(if $(filter 1,$(PYTEST_WORKERS)),,--dist loadfile -n $(PYTEST_WORKERS))

PYTHON_PATHS := $(PROBE_PROJECT) libs/wing-sdk scripts
PYTHON_CONFIG := $(PROBE_PROJECT)/pyproject.toml
RUFF := $(UV_RUN) ruff
RUFF_FMT_CHECK := $(RUFF) format --check --config $(PYTHON_CONFIG) $(PYTHON_PATHS)

test-python:
	$(UV_RUN) pytest --rootdir=. -c libs/wing-sdk/pyproject.toml libs/wing-sdk/tests/ scripts/tests/ $(PYTEST_WORKER_ARGS)

# 保留每一项的失败输出，最后统一返回失败。
check-python:
	@failed=0; \
	check() { name="$$1"; shift; echo "🔍 Running $$name..."; \
		if "$$@"; then echo "✅ $$name passed"; else echo "❌ $$name failed"; failed=1; fi; }; \
	check ruff $(RUFF) check --config $(PYTHON_CONFIG) $(PYTHON_PATHS); \
	check 'ruff format' $(RUFF_FMT_CHECK); \
	check ty $(UV_RUN) ty check $(PROBE_PROJECT) libs/wing-sdk; \
	check vulture $(UV_RUN) vulture --config $(PYTHON_CONFIG); \
	check 'comment budget' $(PYTHON) scripts/ci/comment_budget.py; \
	check 'rust pool selftest' $(PYTHON) scripts/test_rust_parallel.py --selftest; \
	check 'bench selftest' $(PYTHON) scripts/bench_tests.py --selftest; \
	check 'perf selftests' $(UV_RUN) pytest -q --timeout=120 scripts/perf; \
	check 'comment budget selftest' $(PYTHON) scripts/ci/comment_budget.py --selftest; \
	exit $$failed

fmt-python:
	$(RUFF) format --config $(PYTHON_CONFIG) $(PYTHON_PATHS)

fmt-check-python:
	$(RUFF_FMT_CHECK)

# 确定性集成测试（假 Provider + 临时 WING_HOME，离线、无外部 API key）。
# 场景见 libs/wing-probe/scenarios/。
#
# xdist 按文件派发（--dist loadfile），worker 默认取 1.5×核数且上限 32。
# 用 PROBE_WORKERS 覆盖。
# WING_TEST_SERIAL=1（排查并发干扰的逃生舱）也归串行——只关组间并行等于没关。
# 解析成 1 时不传 -n/--dist：逃生舱要的是原样的串行，不是"xdist 里只开一个 worker"。
PROBE_WORKERS ?= $(shell if [ -n "$(WING_TEST_SERIAL)" ] && [ "$(WING_TEST_SERIAL)" != "0" ]; then echo 1; else n=$$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4); w=$$((n + n / 2)); [ "$$w" -gt 32 ] && w=32; echo $$w; fi)
PROBE_WORKER_ARGS = $(if $(filter 1,$(PROBE_WORKERS)),,--dist loadfile -n $(PROBE_WORKERS))

GO_PROBE_ARGS ?=
# CI 默认逐节点和逐进程核验。仅本地筛选或收集时显式关闭。
GO_PROBE_STRICT ?= 1
GO_PROBE_REPORT = $(if $(filter 0,$(GO_PROBE_STRICT)),,--execution-report "$(GO_OUT)/probe-go-execution.json")

test-probe: build
	$(PYTHON) scripts/ci/go_probe.py --selftest
	WING_BIN="$(WING_CLI)" $(PYTHON) scripts/ci/go_probe.py --tree "$(CURDIR)" \
		--go "$(GO)" --binary "$(GO_GATEWAY)" $(GO_PROBE_REPORT) -- \
		--timeout=120 $(PROBE_WORKER_ARGS) $(GO_PROBE_ARGS)

# 覆盖率脚本自行构建本树 CLI 和插桩网关，始终执行完整核验。
test-probe-cov:
	PROBE_WORKERS="$(PROBE_WORKERS)" $(PYTHON) scripts/ci/go_probe_coverage.py \
		--tree "$(CURDIR)" --out-dir "$(GO_OUT)/probe-coverage"

# ── Rust ──────────────────────────────────────────────────────

# clippy 带 --all-targets：默认目标集不含 benches / examples / 集成测试，
# 少了它这些目标会无声腐烂（曾经的实例：benches 里 CellContext 缺字段，
# 编译不过却谁也不知道）。代价是这几个目标也在门禁里编译一遍。
check-rust: fmt-check-rust
	@echo "🔍 Running cargo clippy (--all-targets)..."; \
	cargo clippy --all-targets --quiet -- -D warnings 2>&1 || { echo "❌ cargo clippy failed"; exit 1; }; \
	echo "✅ cargo clippy passed"

fmt-rust:
	cargo fmt

fmt-check-rust:
	cargo fmt --check || { echo "❌ cargo fmt failed" >&2; exit 1; }
	@echo "✅ cargo fmt passed"

# ── 增量（patch）覆盖率门禁 ──────────────────────────────────────
# CI 显式传入 PR 基线；本地比较已提交的改动。阈值由 CI 报告脚本按变量名读取。
PATCH_COV_MIN ?= 90.0
PATCH_BASE ?= origin/develop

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
# `uv run --project libs/wing-probe python scripts/test_rust_parallel.py --selftest`。
#
# 插桩构建会额外产出一整套 target/llvm-cov-target，并且与普通构建的产物互不通用
# （见下面 test-rust-cov）——本地日常测试不需要为覆盖率付这个代价，覆盖率交给 CI 跑。
RUST_TEST_ARGS ?=
test-rust:
	$(PYTHON) scripts/test_rust_parallel.py $(RUST_TEST_ARGS)

# Rust 测试（插桩构建；覆盖率产物供上面的增量门禁与 PR 评论复用）。
# 本地复现覆盖率问题时连同 doctests 一起跑。CI 将普通构建的 doctests 放在 rust-static。
#
# - cargo-llvm-cov 是 cargo 子命令、不在 Cargo.toml 依赖里：缺失时硬失败 + 安装指引，
#   不静默退化成裸 `cargo test` —— 那样「跑过了」而门禁没有数据。
# - doctests 单独一条：cargo-llvm-cov 的 --doctests 依赖 nightly 的 -Z unstable-options，
#   stable 上不可用；分开跑保持与 `cargo test` 相同的目标覆盖面。
# - 插桩构建在 target/llvm-cov-target/，与普通构建各自复用依赖。
.PHONY: test-rust-instrumented require-llvm-cov
require-llvm-cov:
	@command -v cargo-llvm-cov >/dev/null 2>&1 || { \
		echo "❌ cargo-llvm-cov not found — the Rust coverage tooling needs it."; \
		echo "   Install:"; \
		echo "     cargo install cargo-llvm-cov --locked"; \
		echo "     rustup component add llvm-tools-preview"; \
		exit 1; \
	}

test-rust-cov: require-llvm-cov
	cargo llvm-cov --workspace
	cargo test --workspace --doc

# 并行执行单测和集成测试，统一生成控制台报告。JSON 和 LCOV 由 CI 的 always() 步骤导出。
test-rust-instrumented: require-llvm-cov
	python3 scripts/ci/rust_coverage.py
	cargo llvm-cov report

# 覆盖率 HTML 报告（本地排查用）
test-rust-html:
	cargo llvm-cov --workspace --html --output-dir target/coverage-rust

# ── Go Gateway ─────────────────────────────────────────────

.PHONY: build-go fmt-go fmt-check-go check-go require-go-test-deps \
        test-go test-go-cov patch-cov-go test-go-race bench-go

GO ?= go
GOFMT ?= gofmt
STATICCHECK_VERSION := v0.8.2
# go -C 改变工作目录。命令行传入的相对路径也按仓库根解析，保留目录名里的空格。
GO_OUT := $(CURDIR)/target/go
ifeq ($(filter /%,$(firstword $(GO_OUT))),)
override GO_OUT := $(CURDIR)/$(GO_OUT)
endif
GO_GATEWAY := $(GO_OUT)/wing-gateway
# capacity 的 orchestrator 固定读取本树 target/go，拒绝构建到别处后误用旧文件。
ifneq ($(filter capacity capacity-selftest,$(MAKECMDGOALS)),)
ifneq ($(GO_GATEWAY),$(CURDIR)/target/go/wing-gateway)
$(error capacity requires target/go/wing-gateway; remove the GO_OUT override)
endif
endif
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
GO_TEST = $(GO) -C gateway test -mod=readonly

require-go-test-deps:
	@command -v rg >/dev/null || { echo "Go tests require ripgrep (rg)" >&2; exit 1; }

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
		if command -v sha256sum >/dev/null; then set -- sha256sum; \
		elif command -v shasum >/dev/null; then set -- shasum -a 256; \
		else echo "bench-go requires sha256sum or shasum" >&2; exit 1; fi; \
		root=$$($(GO) -C gateway env GOROOT); tools=$$($(GO) -C gateway env GOTOOLDIR); \
		"$$@" "$$root/bin/go" "$$tools/compile"; \
		printf 'packages=%s bench=%s count=%s GOMAXPROCS=%s\n' "$(GO_TEST_PACKAGES)" "$$GO_BENCH" "$$GO_BENCH_COUNT" "$$GOMAXPROCS"; \
	} > "$(GO_OUT)/bench-go-meta.txt"
	@out="$(GO_OUT)/bench-go.txt"; \
	$(GO) -C gateway test -mod=readonly -run '^$$' -bench "$$GO_BENCH" -benchmem -count "$$GO_BENCH_COUNT" \
		$(GO_TEST_PACKAGES) > "$$out" 2>&1 || { cat "$$out"; exit 1; }; \
	cat "$$out"; \
	grep -Eq '^Benchmark[^[:space:]]*[[:space:]]+[1-9][0-9]*[[:space:]]+' "$$out" || \
		{ echo "No Go benchmark samples for $$GO_BENCH" >&2; exit 1; }
