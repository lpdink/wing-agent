# wing/build_info.py
"""网关构建信息（版本 + commit hash）。

构建/安装时由 ``libs/core/hatch_build.py`` 注入 ``wing/_build_info.py``；
本模块是运行期唯一的读取口——只读生成文件，不做任何 git 调用。

取值在模块导入时定型（即进程启动快照）：生成文件即使被后续重装刷新，
已启动的进程仍报告启动时那份构建信息。生成文件缺失（未经构建的源码树）
时 ``get_version()`` 返回 None，由 :func:`resolve_version` 兜底到发行包元数据 / ``dev``。
"""

from __future__ import annotations

from importlib.metadata import PackageNotFoundError
from importlib.metadata import version as _dist_version


def _load_build_info() -> tuple[str | None, str | None]:
    """读取生成文件，返回 (version, commit)；生成文件缺失时返回 (None, None)。"""
    try:
        from wing._build_info import commit, version
    except ImportError:  # 未经构建的源码树（无生成文件）
        return None, None
    return version, commit


_version, _commit = _load_build_info()


def get_version() -> str | None:
    """构建时注入的包版本（hatch-vcs 从 git tag 推导）；不可用时返回 None。"""
    return _version


def get_commit() -> str | None:
    """构建时注入的 commit hash（短）；不可用时返回 None。"""
    return _commit


#: 版本兜底查的发行包（按顺序）：整体安装是 ``wing-agent``，单装网关是 ``wing-gateway``。
_VERSION_DISTS = ("wing-agent", "wing-gateway")


def resolve_version() -> str:
    """网关版本号：构建信息（构建时注入）→ 发行包元数据 → ``dev``。

    构建信息是主路径：发版 wheel 与 ``pip install libs/core`` 的开发环境都能拿到
    网关自身构建时的版本（元数据仅在旧安装缺生成文件时兜底）。

    ``/api/health``、设置面板与实例锁的占位者身份共用这一份口径——版本号是这三处
    共同的身份面，不该各算各的。
    """
    if (build_version := get_version()) is not None:
        return build_version
    for dist in _VERSION_DISTS:
        try:
            return _dist_version(dist)
        except PackageNotFoundError:
            continue
    return "dev"
