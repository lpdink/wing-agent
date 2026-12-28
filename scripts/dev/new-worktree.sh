#!/usr/bin/env bash
# 建一个 worktree，并从模板克隆构建缓存 —— 让新工作区只付"差异"的磁盘，而不是一整套产物。
#
# 为什么要克隆：Rust 的构建产物是按路径独立的一整套。裸 `git worktree add` 之后，
# 首次构建会凭空造出整套 target/；而在支持写时复制的文件系统（APFS / btrfs / XFS）上，
# 克隆近乎免费，随后只需重编工作区自己的 crate（外部依赖的产物可直接复用）。
#
# 只复制 target/debug 的构建缓存。新树的 CLI 和网关由本树 make 构建，
# Probe 的虚拟环境包含绝对路径，按需在新树单独创建。
#
# 用法：
#   scripts/dev/new-worktree.sh <name> [base-ref] [branch]
# 默认 base = origin/develop，branch = feature/<name>（分支已存在时直接挂上去）；
# 落点是 <主仓同级>/wing-worktree/<name>（可用 WING_WORKTREE_ROOT 覆盖）。
set -euo pipefail

NAME="${1:?usage: new-worktree.sh <name> [base-ref] [branch]}"
BASE="${2:-origin/develop}"
BRANCH="${3:-feature/$NAME}"

ROOT="$(git rev-parse --show-toplevel)"
TEMPLATE_TARGET="$ROOT/target"
WT_ROOT="${WING_WORKTREE_ROOT:-$(dirname "$ROOT")/wing-worktree}"
WT="$WT_ROOT/$NAME"

if [ -e "$WT" ]; then
  echo "❌ $WT 已存在" >&2
  exit 1
fi

mkdir -p "$WT_ROOT"

if git -C "$ROOT" show-ref --verify --quiet "refs/heads/$BRANCH"; then
  git -C "$ROOT" worktree add "$WT" "$BRANCH"
  echo "✅ worktree: ${WT}（复用已有分支 ${BRANCH}）"
else
  git -C "$ROOT" worktree add -b "$BRANCH" "$WT" "$BASE"
  echo "✅ worktree: ${WT}（branch $BRANCH ← ${BASE}）"
fi

seed_target() {
  local src="$TEMPLATE_TARGET/debug" dst="$WT/target/debug" err
  if ! mkdir "$WT/target"; then
    echo "⚠️  无法新建缓存目录，跳过克隆" >&2
    return 0
  fi

  if err=$(cp -c -R "$src" "$dst" 2>&1); then
    :
  elif cp --version 2>/dev/null | grep -q "GNU coreutils" &&
    err=$(cp -a --reflink=auto "$src" "$dst" 2>&1); then
    :
  else
    rm -rf "$WT/target"
    echo "⚠️  target 克隆失败（已回滚，首次构建会全量重编）：" >&2
    echo "$err" >&2
    return 0
  fi

  rm -f "$dst/wing" "$dst/wing.d"
  if [ -f "$TEMPLATE_TARGET/.rustc_info.json" ]; then
    cp "$TEMPLATE_TARGET/.rustc_info.json" "$WT/target/" 2>/dev/null || true
  fi
  echo "✅ 已克隆 target/debug（写时复制，物理占用≈0）"
}

if [ -d "$TEMPLATE_TARGET/debug" ] && [ ! -L "$TEMPLATE_TARGET/debug" ]; then
  seed_target
else
  echo "ℹ️  主仓没有 target/debug，跳过克隆（首次构建会全量重编）"
fi

cat <<EOF

下一步：
  cd "$WT"
  make build
  uv sync --project libs/wing-probe --locked  # 仅运行 Probe 或 Python 工具时需要

收尾（用完就还，别囤）：
  git -C "$ROOT" worktree remove "$WT"
EOF
