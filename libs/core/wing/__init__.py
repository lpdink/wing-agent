"""wing — agent runtime 核心包。

包入口保持零 import 副作用。组合根与测试侧显式执行三件安装动作：

  - 内置工具注册：``import wing.tools``（模块导入触发装饰器注册）
  - 审计订阅：``wing.audit.install()``
  - 指标事件与重试观测：``wing.telemetry.events.install()``（装配名 ``install_metrics``）

生产落点：``WingRuntime.__init__``（唯一的进程级组装点）；
测试落点：``libs/core/tests/conftest.py``（测试大量直构 SessionManager，
绕过 WingRuntime）。
"""
