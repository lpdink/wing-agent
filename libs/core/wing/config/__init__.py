# wing/config/__init__.py
"""wing/config 包 — 配置模型、加载单例、设置目录树与规范形 YAML emitter。

公共 API 通过此 __init__ re-export（消费方 import 路径不变）：

    from wing.config import Config, get_config, load_config, get_headers, S, build_catalog, ...

内部模块：``models``（pydantic 配置模型 + 模型目录（id 空间）/ 能力 / 展示名解析）·
``spec``（声明层：``S(...)`` / ``SettingMeta`` / ``ApplyScope``，字段元信息的唯一来源）·
``problems``（跨字段检查的纯函数 + ``ConfigProblem``，加载期与设置面板共用）·
``catalog``（设置目录树：``SettingNode`` / ``build_catalog()`` / ``parse_path()``）·
``groups``（业务分组表：``SETTING_GROUPS`` / ``build_groups()``——界面分类的唯一声明处）·
``emit``（规范形 YAML emitter：默认模板与保存路径共用，文件里只有分隔行与注释掉的默认值）·
``document``（``config.yaml`` 的稀疏文档视图：读 / 合并默认值 / 密文三态 / 问题定位）·
``boot``（启动读取 ``boot_config()``——永不抛，降级启动的数据面）·
``loader``（WING_HOME 解析 + 配置单例加载）·
``user_agent``（UA 预设与请求头构造）。
"""

from .catalog import (
    ChoiceSpec,
    PathStep,
    SettingKind,
    SettingNode,
    build_catalog,
    parse_path,
)
from .emit import default_document, emit_config_yaml
from .groups import SETTING_GROUPS, SettingGroup, build_groups, group_of
from .loader import (
    get_config,
    get_config_path,
    get_sessions_path,
    get_wing_home,
    load_config,
    reset_config,
)
from .models import (
    DEFAULT_CONTEXT_WINDOW_TOKENS,
    DEFAULT_KEEP_RECENT_TOKENS,
    AgentConfig,
    ApiKeyEntry,
    AuthConfig,
    CommandsConfig,
    Config,
    EvictionConfig,
    FleetConfig,
    FleetHostConfig,
    GatewayConfig,
    ImagesConfig,
    LogConfig,
    ModelCapabilities,
    ModelGroup,
    ModelRef,
    ModelSpec,
    ProviderConfig,
    SessionsConfig,
    ToolResultTruncateConfig,
    UserAgentConfig,
    resolve_model_capabilities,
    resolve_model_display_name,
)
from .problems import ConfigProblem, ProblemKind, cross_field_problems
from .spec import ApplyScope, SettingMeta, S, setting_meta
from .user_agent import get_headers

__all__ = [
    "AgentConfig",
    "ApiKeyEntry",
    "ApplyScope",
    "AuthConfig",
    "ChoiceSpec",
    "CommandsConfig",
    "Config",
    "ConfigProblem",
    "DEFAULT_CONTEXT_WINDOW_TOKENS",
    "DEFAULT_KEEP_RECENT_TOKENS",
    "EvictionConfig",
    "FleetConfig",
    "FleetHostConfig",
    "GatewayConfig",
    "ImagesConfig",
    "LogConfig",
    "ModelCapabilities",
    "ModelGroup",
    "ModelRef",
    "ModelSpec",
    "PathStep",
    "ProblemKind",
    "ProviderConfig",
    "S",
    "SETTING_GROUPS",
    "SessionsConfig",
    "SettingGroup",
    "SettingKind",
    "SettingMeta",
    "SettingNode",
    "ToolResultTruncateConfig",
    "UserAgentConfig",
    "build_catalog",
    "build_groups",
    "cross_field_problems",
    "default_document",
    "emit_config_yaml",
    "get_config",
    "get_config_path",
    "get_sessions_path",
    "get_headers",
    "get_wing_home",
    "group_of",
    "load_config",
    "parse_path",
    "reset_config",
    "resolve_model_capabilities",
    "resolve_model_display_name",
    "setting_meta",
]
