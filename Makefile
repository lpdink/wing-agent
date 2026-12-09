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

run:
	cargo run

# An explicit override is passed to Cargo. Otherwise Cargo resolves its own root.
INSTALL_ROOT ?=

install: build-go
	bash scripts/install_gateway.sh "$(GO_GATEWAY)" "$(INSTALL_ROOT)"

# ── 统一入口（Python + Rust）─────────────────────────────────

# 职责划分：`check` 只跑静态检查、`test` 只跑测试 —— 两者不重合，可以放心连跑
# （同一件事不会被跑两遍；组清单见 scripts/collect_output.sh）。
check:
	bash scripts/collect_output.sh check

fmt: fmt-python fmt-rust fmt-go

# 与 CI 的格式门禁等价，供 pre-commit 快速拦截。
fmt-check: fmt-check-python fmt-check-rust fmt-check-go

# 只跑测试，不做静态检查（与 `check` 不重合）。
test:
	bash scripts/collect_output.sh test

GATEWAY_ARGS ?=
gateway: build-go
	"$(GO_GATEWAY)" $(GATEWAY_ARGS)

# ── Python ────────────────────────────────────────────────────

# 单测并行度：独占时 min(8, 核数)，与另外两组同时跑时降到约 1/3 核数。
# `--dist loadfile` 把**整文件**派给一个 worker，所以墙钟 ≈ max(总工作量 / n, 最长
# 单文件)：12 核本机实测全套 ≈14s 工作量、最长单文件 ≈2s——n=8 已贴到「最长单文件」
# 那条下界，再加 worker 只多付每进程的启动与导入开销。xdist 每个 worker 是独立进程，
# 只看本文件内的状态；跨文件的时序耦合由 `--dist loadfile` 挡掉。
#
# `WING_TEST_BUDGET_PYTEST`（数值）由 `scripts/collect_output.sh` 在三组并行时导出：
# 三组各自按"我独占整机"来配并行度时，机器被压到两倍以上超订，**每一组都变慢**；
# 份额的算法与实测都在那一处（全仓唯一），这里只消费。不导出时按独占算——单独跑
# 一组的人仍然拿满。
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
	uv run pytest libs/core/tests/ libs/wing-sdk/tests/ $(PYTEST_WORKER_ARGS)

test-python-cov:
	uv run pytest libs/wing_hooks/tests/ --cov --cov-report= $(PYTEST_WORKER_ARGS)
	uv run pytest libs/core/tests/ libs/wing-sdk/tests/ --cov --cov-append \
		$(PYTEST_WORKER_ARGS)

# 覆盖率 HTML 报告（本地排查用；总量口径见 pyproject 的 [tool.coverage.*] ——
# 总量只作参考，PR 门禁是增量覆盖率：make patch-cov-python）
test-python-html:
	uv run pytest libs/wing_hooks/tests/ --cov --cov-report= $(PYTEST_WORKER_ARGS)
	uv run pytest libs/core/tests/ libs/wing-sdk/tests/ --cov --cov-append \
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

test-probe:
	uv run pytest $(PROBE_PYTEST_ARGS)

# 集成覆盖率：采集 probe 运行期间的网关（wing）和客户端/远程工具宿主（wing_sdk）。
# 数据独立于单测覆盖率。采集链路见
# scripts/ci/probe_coverage.py：引导脚本 + 刷盘信号 + combine → coverage-probe.json。
# 场景红的 run 也照样导出（覆盖率最需要看的正是"红在哪"）。
test-probe-cov:
	uv run python scripts/ci/probe_coverage.py --out-json coverage-probe.json \
		$(PROBE_PYTEST_ARGS)

# 同上的 HTML 报告（本地排查用：哪个网关路径没被场景碰到）→ target/coverage-probe/
test-probe-cov-html:
	uv run python scripts/ci/probe_coverage.py --out-json coverage-probe.json \
		--html target/coverage-probe $(PROBE_PYTEST_ARGS)

check-python:
	@RUFF_FAILED=0; RUFF_FMT_FAILED=0; TY_FAILED=0; VULTURE_FAILED=0; SELFTEST_FAILED=0; \
	echo "🔍 Running ruff..."; \
	if ! uv run ruff check libs/ scripts/ gateway/packaging/; then RUFF_FAILED=1; echo "❌ ruff failed"; else echo "✅ ruff passed"; fi; \
	echo ""; \
	echo "🔍 Running ruff format check..."; \
	if ! uv run ruff format --check libs/ scripts/ gateway/packaging/; then RUFF_FMT_FAILED=1; echo "❌ ruff format failed"; else echo "✅ ruff format passed"; fi; \
	echo ""; \
	echo "🔍 Running ty..."; \
	if ! uv run ty check libs; then TY_FAILED=1; echo "❌ ty failed"; else echo "✅ ty passed"; fi; \
	echo ""; \
	echo "🔍 Running vulture..."; \
	if ! uv run vulture; then VULTURE_FAILED=1; echo "❌ vulture failed"; else echo "✅ vulture passed"; fi; \
	echo ""; \
	echo "🔍 Running script selftests..."; \
	if ! uv run python scripts/test_rust_parallel.py --selftest; then SELFTEST_FAILED=1; echo "❌ rust pool selftest failed"; else echo "✅ rust pool selftest passed"; fi; \
	if ! uv run python scripts/bench_tests.py --selftest; then SELFTEST_FAILED=1; echo "❌ bench selftest failed"; else echo "✅ bench selftest passed"; fi; \
	echo ""; \
	if [ $$RUFF_FAILED -eq 1 ] || [ $$RUFF_FMT_FAILED -eq 1 ] || [ $$TY_FAILED -eq 1 ] || [ $$VULTURE_FAILED -eq 1 ] || [ $$SELFTEST_FAILED -eq 1 ]; then \
		echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"; \
		echo "❌ Python check failed"; \
		exit 1; \
	fi

fmt-python:
	uv run ruff format libs/ scripts/ gateway/packaging/

fmt-check-python:
	uv run ruff format --check libs/ scripts/ gateway/packaging/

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
# PR 的**改动行**必须有测试覆盖（行级：Python 语句行 / Rust 行）。门禁在 CI 的
# python-check / rust-check 两个 job 里跑 patch-cov-python-json / patch-cov-rust；
# 阈值与基线在此声明，被门禁与 PR 评论共同读取（scripts/ci/*.py 按变量名解析）。
#
# 依据（2026-10）：总量行级 ~92%（Rust）/ 合并语句+分支 96%（Python），增量门禁
# 取 90% —— 定位是「防倒退」：给代码搬家（重构）与平台分支留出余量，同时挡住
# 整块新代码裸奔。总量覆盖率不再做门禁，只进 PR 评论做参考。
#
# `?=` 允许本地/CI 用环境变量覆盖：CI 传 PATCH_BASE=origin/<目标分支> 与目标分支
# 的 merge-base 对齐；本地默认 origin/develop（先提交再判——diff 只看提交，不看
# 工作区）。演练门禁失败：PATCH_COV_MIN=99 make patch-cov-python。
PATCH_COV_MIN ?= 90.0
PATCH_BASE ?= origin/develop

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
# （或三组一起退化成串行：WING_TEST_SERIAL=1）。规则的离线自检：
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

# ── Go Gateway ─────────────────────────────────────────────────

.PHONY: build-go build-go-cov package-go check-go test-go test-go-race test-go-cov \
        fmt-go fmt-check-go test-probe-go test-probe-go-full \
        test-probe-go-cov test-probe-go-coverage-guard test-probe-python-contract \
        build-python-gateway-baseline patch-cov-go

GO ?= go
GOFMT ?= gofmt
# Keep compiler coverage intervals and covdata on the same toolchain in CI and locally.
GO_COVERAGE_TOOLCHAIN := go$(shell cat gateway/.go-coverage-version)
GO_COVERAGE_ENV = GOTOOLCHAIN=$(GO_COVERAGE_TOOLCHAIN)
GO_COVERAGE = $(GO_COVERAGE_ENV) $(GO)
STATICCHECK_VERSION := v0.8.2
GO_OUT := $(CURDIR)/target/go
GO_GATEWAY := $(GO_OUT)/wing-gateway
GO_COVER_GATEWAY := $(GO_OUT)/wing-gateway-cover
GO_UNIT_COVERAGE := $(GO_OUT)/coverage-unit.out
GO_PROBE_COVERAGE := $(GO_OUT)/coverage-probe.out
PYTHON_GATEWAY_BASE := 0f0cff788da9a81dc443467c956f723ef2b4b585
PYTHON_GATEWAY_BASE_VERSION := 0.8.1.dev22+g0f0cff78
PYTHON_GATEWAY_BASE_DIR := $(GO_OUT)/python-baseline/$(PYTHON_GATEWAY_BASE)
PYTHON_GATEWAY_BASE_BIN := $(PYTHON_GATEWAY_BASE_DIR)/.venv/bin/wing-gateway
PYTHON_GATEWAY_BIN ?=
GO_PROBE_ARGS ?=
# Set to 0 for intentional local pytest filtering, never for the branch gate.
GO_PROBE_STRICT ?= 1
go_probe_execution = $(if $(filter 1,$(GO_PROBE_STRICT)),--execution-report "$(GO_OUT)/$(1)-execution.json")
GO_PROBE_PYTEST_ARGS = --timeout=120 $(PROBE_WORKER_ARGS) $(GO_PROBE_ARGS)
GO_GATEWAY_VERSION ?= $(shell git describe --tags --always)
GO_GATEWAY_COMMIT ?= $(shell git rev-parse HEAD | cut -c1-7)
GO_GATEWAY_LDFLAGS = -ldflags '-X main.version=$(GO_GATEWAY_VERSION) -X main.commit=$(GO_GATEWAY_COMMIT)'

build-go:
	mkdir -p "$(GO_OUT)"
	CGO_ENABLED=0 $(GO) -C gateway build -mod=readonly -trimpath $(GO_GATEWAY_LDFLAGS) \
		-o "$(GO_GATEWAY)" ./cmd/wing-gateway

package-go: build-go
	@set -eu; cd "$(GO_OUT)"; \
	platform="$$($(GO) env GOOS)-$$($(GO) env GOARCH)"; \
	archive="wing-gateway-$$platform.tar.gz"; \
	tar -czf "$$archive" wing-gateway -C "$(CURDIR)" LICENSE; \
	shasum -a 256 "$$archive" > "$$archive.sha256"

build-go-cov:
	mkdir -p "$(GO_OUT)"
	$(GO_COVERAGE) -C gateway build -mod=readonly $(GO_GATEWAY_LDFLAGS) \
		-covermode=atomic -cover -tags wing_probe_coverage \
		-o "$(GO_COVER_GATEWAY)" ./cmd/wing-gateway

fmt-go:
	$(GOFMT) -w gateway

fmt-check-go:
	@files=$$($(GOFMT) -l gateway) || exit $$?; \
	if [ -n "$$files" ]; then printf '%s\n' "$$files"; exit 1; fi

check-go: fmt-check-go
	$(GO) -C gateway mod verify
	$(GO) -C gateway vet -mod=readonly ./...
	cd gateway && $(GO) run honnef.co/go/tools/cmd/staticcheck@$(STATICCHECK_VERSION) ./...

test-go:
	$(GO) -C gateway test -mod=readonly ./...

test-go-race:
	$(GO) -C gateway test -mod=readonly -race ./...

test-go-cov:
	mkdir -p "$(GO_OUT)"
	rm -f "$(GO_UNIT_COVERAGE).toolchain"
	$(GO_COVERAGE) -C gateway test -mod=readonly -covermode=atomic -coverpkg=./... \
		-coverprofile="$(GO_UNIT_COVERAGE)" ./...
	$(GO_COVERAGE) -C gateway tool cover -func="$(GO_UNIT_COVERAGE)"
	$(GO_COVERAGE) -C gateway env GOVERSION > "$(GO_UNIT_COVERAGE).toolchain"

test-probe-go: build-go
	uv run python scripts/ci/go_probe.py go --go "$(GO)" --binary "$(GO_GATEWAY)" $(call go_probe_execution,probe-go) -- $(GO_PROBE_PYTEST_ARGS)

test-probe-go-full: build-go
	uv run python scripts/ci/go_probe.py go-full --go "$(GO)" --binary "$(GO_GATEWAY)" $(call go_probe_execution,probe-go-full) -- $(GO_PROBE_PYTEST_ARGS)

build-python-gateway-baseline:
	mkdir -p "$(PYTHON_GATEWAY_BASE_DIR)"
	bash -o pipefail -c 'git archive $(PYTHON_GATEWAY_BASE) | tar -xf - -C "$$1"' _ "$(PYTHON_GATEWAY_BASE_DIR)"
	UV_PROJECT_ENVIRONMENT="$(PYTHON_GATEWAY_BASE_DIR)/.venv" \
		WING_COMMIT_HASH=$(PYTHON_GATEWAY_BASE) \
		SETUPTOOLS_SCM_PRETEND_VERSION=$(PYTHON_GATEWAY_BASE_VERSION) \
		uv sync --project "$(PYTHON_GATEWAY_BASE_DIR)" --locked --no-editable --no-install-package wing-cli

test-probe-python-contract: $(if $(PYTHON_GATEWAY_BIN),,build-python-gateway-baseline)
	uv run python scripts/ci/go_probe.py python \
		--binary "$(or $(PYTHON_GATEWAY_BIN),$(PYTHON_GATEWAY_BASE_BIN))" \
		$(call go_probe_execution,probe-python) -- $(GO_PROBE_PYTEST_ARGS)

test-probe-go-coverage-guard: build-go-cov
	$(GO_COVERAGE_ENV) uv run python scripts/ci/test_go_probe_coverage.py "$(GO_COVER_GATEWAY)" --go "$(GO)"

test-probe-go-cov: build-go-cov
	@set -eu; \
	rm -f "$(GO_PROBE_COVERAGE)" "$(GO_PROBE_COVERAGE).toolchain"; \
	status=0; \
	$(GO_COVERAGE_ENV) uv run python scripts/ci/go_probe.py go --go "$(GO)" --binary "$(GO_COVER_GATEWAY)" \
		--coverage-profile "$(GO_PROBE_COVERAGE)" $(call go_probe_execution,probe-go-coverage) \
		-- $(GO_PROBE_PYTEST_ARGS) || status=$$?; \
	if [ -s "$(GO_PROBE_COVERAGE)" ]; then \
		$(GO_COVERAGE) -C gateway tool cover -func="$(GO_PROBE_COVERAGE)"; \
		$(GO_COVERAGE) -C gateway env GOVERSION > "$(GO_PROBE_COVERAGE).toolchain"; \
	fi; \
	exit "$$status"

patch-cov-go:
	@set -eu; \
	for profile in "$(GO_UNIT_COVERAGE)" "$(GO_PROBE_COVERAGE)"; do \
		if [ ! -s "$$profile" ] || [ ! -f "$$profile.toolchain" ] || \
			[ "$$(cat "$$profile.toolchain")" != "$(GO_COVERAGE_TOOLCHAIN)" ]; then \
			printf '%s requires %s coverage. Run make test-go-cov test-probe-go-cov.\n' \
				"$$profile" '$(GO_COVERAGE_TOOLCHAIN)' >&2; \
			exit 1; \
		fi; \
	done
	python3 scripts/ci/patch_coverage.py --lang go --coverage "$(GO_UNIT_COVERAGE)" \
		--coverage-extra "$(GO_PROBE_COVERAGE)" --base $(PATCH_BASE) \
		--min $(PATCH_COV_MIN) --out-json "$(GO_OUT)/patch.json"
