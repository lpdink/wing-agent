# wing/hooks/__init__.py
"""wing/hooks 包 — Hook 扩展点：注册表 + 配置文件加载。

11 归位：顶层 ``hook_registry.py`` 与 ``config.load_hooks``（加载器）合成一个包——
注册表与它的加载器住一处。符号名不变，公共入口经包根 re-export：

    from wing.hooks import HookRegistry, hooks, load_hooks

内部模块：``registry``（HookRegistry 管道 + 全局单例 hooks）·
``loader``（glob 匹配 .py 文件并 import，注册经 ``hooks.on()`` 装饰器发生；
``load_hooks`` 返回加载失败清单 ``HookLoadFailure``，``hook_failure_detail`` 把
它收成一行可读摘要）。

``before_session_start`` 接收正在初始化的 ``Session``，同步运行。显式创建时，
hook 执行期间会话尚未注册，按 ID 查询看不到自己，也不能依赖会话注册后的同步
事件投递。通过参数访问会话，hook 修改的元数据与创建参数在注册前一起提交。

Fork 先保存分叉历史和元数据，再构造并注册子会话，随后运行此 hook。子会话在
hook 期间已可查询，事件可经工作集路由。使用已注册的对象可防止查询将已持久化
的子会话重复水合。恢复或收养既有会话时不执行此 hook。
"""

from .loader import HookLoadFailure, hook_failure_detail, load_hooks
from .registry import HookRegistry, hooks

__all__ = [
    "HookLoadFailure",
    "HookRegistry",
    "hook_failure_detail",
    "hooks",
    "load_hooks",
]
