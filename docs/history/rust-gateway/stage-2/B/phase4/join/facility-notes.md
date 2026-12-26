> 来源 `T/B/phase4/join/README.md`，原件第 1–20 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# B phase 4 独立真实验收设施

产品 checkout 为 `rp-B-merge`。`merge/` 保留实际冲突三方、状态和裁决结果。产品和基线见 [交接](handoff.md) 与 [台账](decisions.md)。冲突原件保留标记，Git 双亲的 `diff --check` 只针对产品树。

`isolated.sh` 建独立用户、网络、PID 与实际数据根，清除编排身份，Cargo jobs 2。锁定 Python 源来自 `git archive 3969411147d84ad89946a90a1cc1a3e16a94dc95` 中 `uv.lock`、`libs/core/wing`、`libs/wing-probe` 与 `libs/wing-sdk`。使用前轮 A 验证的锁定 Python 环境执行原版 pytest。`cargo-home` 只复用 registry 输入和 copied cache。`inputs/` 仅包含 C 原始大历史与 Xdeep 合成样本的验证副本，文件摘要见 `logs/input.sha256`。

```text
E=T/B/phase4/join
label=integration
Z="$E/wire-pool/$label"
mkdir -p "$Z"
git archive HEAD | tar -x -C "$Z"
for patch in instrument instrument_review instrument_wire_pool instrument_fact_admission; do
    python3 -B "$E/probe/$patch.py" "$Z"
done
"$E/probe/phase4-stock.sh" "$label"
"$E/probe/phase4-delivery.sh" "$label"
```

`phase4-stock` 顺序运行锁定 release、原版三轮、深历史、大历史和 Xdeep 两条原回放用例。`phase4-delivery` 顺序运行真实 TCP 门控、成功入场、错误与组合、普通库、LLVM 库、入口和静态检查。依赖的前轮工件包括真实 errno 拦截器、计数器、深历史 TCP ready 探针与 Xdeep 锁定旧客户端。只在隔离进程使用它们。`resume/` 和 `logs/` 保留原始 stdout、失败及各项码。
