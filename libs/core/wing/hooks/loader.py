# wing/hooks/loader.py
"""hook 文件加载器（11 归位：自 ``wing/config/loader.py`` 抽出）。

每个匹配的 ``.py`` 文件被 import；hook 注册在 import 期由 ``hooks.on()``
装饰器完成——加载器只执行文件，不注册任何 handler。

函数体逐字搬迁（含函数内的 glob / importlib / log 懒加载）；新模块补一个
模块级 ``Path`` import（原函数依赖 ``config/loader.py`` 的模块级 ``Path``）。

**失败要带得出来**：单个文件加载失败不再只是日志里的一行——``load_hooks`` 把
失败清单交回调用方（仍然不抛异常、其余文件照常加载），由调用方决定怎么呈现
（reload 的 hooks 项 detail / 启动的一行 ERROR）。日志与失败清单里的路径一律
是绝对路径（相对 glob 也归一化）：网关 cwd 不一定是读日志那个人的 cwd。
"""

from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True)
class HookLoadFailure:
    """一个加载失败的 hook 文件：绝对路径 + 失败原因（``异常类名: 消息``）。"""

    path: str
    error: str


def hook_failure_detail(failures: Sequence[HookLoadFailure]) -> str:
    """把失败清单收成一行摘要（reload 的 detail 与启动的 ERROR 共用同一份措辞）。

    带**绝对路径**而不是 basename：不同目录下的同名 hook 撞在一行里就分不清是谁，
    而相对 glob 的路径还依赖网关 cwd，读回执的人拿不到。
    不截断——文件名正是这里要让人看见的东西。
    """
    details = "; ".join(f"{f.path} ({f.error})" for f in failures)
    return f"{len(failures)} 个 hook 文件加载失败: {details}"


def load_hooks(hooks_patterns: list[str]) -> list[HookLoadFailure]:
    """Load hook files from glob patterns.

    Each matched .py file is imported; hook registration happens
    via the ``hooks.on()`` decorator during import.

    返回加载失败的文件清单（没有失败 = 空列表）。**单个文件失败不抛异常、不影响
    其余文件**——返回值是调用方拿到「有文件没加载上」的唯一途径，丢弃它等于把
    失败退回成一行 WARNING。
    """
    import glob
    import importlib
    import importlib.util

    from wing.common.logger import log

    failures: list[HookLoadFailure] = []
    for pattern in hooks_patterns:
        expanded = Path(pattern).expanduser()
        matched_files = sorted(glob.glob(str(expanded)))
        if not matched_files:
            log.info(f"No hook files matched pattern: {pattern}")
            continue

        for file_path in matched_files:
            # 绝对路径：glob 模式写相对路径时（如 ``hooks/*.py``）拿到的也是相对
            # 网关 cwd 的，读回执 / 日志的人未必知道那个 cwd —— 定位不到文件。
            file_path = Path(file_path).absolute()
            if not file_path.is_file() or file_path.suffix != ".py":
                continue

            module_name = f"wing_hook_{file_path.stem}"

            try:
                spec = importlib.util.spec_from_file_location(
                    module_name, str(file_path)
                )
                if spec is None or spec.loader is None:
                    log.warning(f"Cannot create import spec for hook file: {file_path}")
                    failures.append(
                        HookLoadFailure(str(file_path), "无法创建 import spec")
                    )
                    continue
                module = importlib.util.module_from_spec(spec)
                spec.loader.exec_module(module)
                log.info(f"Loaded hook file: {file_path}")
            except Exception as e:
                log.warning(f"Failed to load hook file {file_path}: {e}")
                # 带异常类名：``str(e)`` 可能是空串（``raise RuntimeError()`` /
                # ``assert False``），只剩 ``path ()`` 就又把原因丢了。
                message = str(e)
                error = (
                    f"{type(e).__name__}: {message}" if message else type(e).__name__
                )
                failures.append(HookLoadFailure(str(file_path), error))
    return failures
