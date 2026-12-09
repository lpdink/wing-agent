#!/usr/bin/env bash
# Use Cargo's reported installation path so its environment and config precedence apply.
set -euo pipefail

binary=$1
root=${2:-}
args=(install --path crates/wing --locked --color never --config term.quiet=false)
if [[ -n "$root" ]]; then
    args+=(--root "$root")
fi

log=$(mktemp)
staged=
trap 'rm -f "$log"; if [[ -n "$staged" ]]; then rm -f "$staged"; fi' EXIT
cargo "${args[@]}" 2>&1 | tee "$log"

# The final Installing/Replacing line names the binary, including spaces in the root.
wing_path=$(sed -nE 's/^[[:space:]]*(Installing|Replacing)[[:space:]]+(.+\/bin\/wing)$/\2/p' "$log" | tail -n 1)
if [[ -z "$wing_path" || ! -f "$wing_path" || ! -x "$wing_path" ]]; then
    echo 'make install: could not identify the wing executable installed by Cargo' >&2
    exit 1
fi

bin=${wing_path%/*}
destination=$bin/wing-gateway
if [[ -d "$destination" ]]; then
    printf 'make install: %s is a directory\n' "$destination" >&2
    exit 1
fi
staged=$(mktemp "$bin/.wing-gateway.XXXXXX")
install -m 0755 "$binary" "$staged"
mv -f "$staged" "$destination"
printf 'Installed wing and wing-gateway in %s\n' "$bin"
