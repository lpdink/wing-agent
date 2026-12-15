# wing/metrics — 用量统计：审计流水 + 会话目录的只读聚合
"""``GET /api/usage`` 的领域层：把 ``audit_*`` 流水与 ``session_catalog`` 目录投影成
「同一组度量 × 一个维度」。Prometheus 指标暴露面（``GET /metrics``）见 :mod:`wing.telemetry`。

分工：

- :mod:`wing.metrics.store` 是**唯一**握有这几张表 SQL 的地方（常量 SQL + 位置绑定 +
  坏行丢弃）；读的是「卷源」或「现算源」（卷不可用时回退），两条源列形状相同；
- :mod:`wing.metrics.measures` 是度量的唯一词表（度量与结果值类型，纯函数）；
- :mod:`wing.metrics.report` 是查询编排（窗口 → 各维度的行 → 线格式），不写 SQL、
  不 import ``gateway``；
- :mod:`wing.metrics.catalog` 是**写侧**：会话目录行的采集与启动回填（目录是派生投影，
  磁盘才是事实源）；
- :mod:`wing.metrics.usage_rollup` 是**写侧**：``usage_rollup``（审计流水的派生投影）
  的回填（``ensure_usage_rollup``）与三条 upsert 常量——后者由 ``audit/recorder.py``
  在同一个事务里跟着审计行发（recorder 才是写侧调用方，方向是 audit → metrics）。

写路径的其余两处不在本包：用户消息行由 ``audit/recorder.py`` 随事件写（与既有三张
``audit_*`` 同一条管道），会话目录行由 ``SessionManager`` 在显式创建与 fork 时调用
:func:`wing.metrics.catalog.record_session_created`。
"""

from __future__ import annotations

from wing.metrics.catalog import backfill_catalog, record_session_created
from wing.metrics.measures import MEASURE_FIELDS, Measures, Row, Window, sum_measures
from wing.metrics.report import (
    GROUP_BY_VALUES,
    MAX_LIMIT,
    ORIGIN_VALUES,
    usage_report,
)
from wing.metrics.store import MetricsStore
from wing.metrics.usage_rollup import ensure_usage_rollup

__all__ = [
    "GROUP_BY_VALUES",
    "MAX_LIMIT",
    "MEASURE_FIELDS",
    "ORIGIN_VALUES",
    "Measures",
    "MetricsStore",
    "Row",
    "Window",
    "backfill_catalog",
    "ensure_usage_rollup",
    "record_session_created",
    "sum_measures",
    "usage_report",
]
