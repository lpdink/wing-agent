"""Agent 配置预览请求与共享配置响应字段。"""

from pydantic import BaseModel, Field

from wing.session.override import AgentOverride, REASONING_EFFORT_VALUES


class ResolveAgentRequest(BaseModel):
    """POST /api/agent/resolve 请求。"""

    template: str | None = Field(default=None, description="默认使用默认 agent 模板")
    agent: AgentOverride | None = Field(default=None, description="Agent 参数覆盖")
    thinking: bool | None = Field(default=None, description="默认跟随 provider 基线")
    workspace: str | None = Field(default=None, description="默认使用网关工作目录")


class AgentConfigurationInfo(BaseModel):
    """配置预览与会话信息共用的生效字段。"""

    model: str = Field(description="当前模型名称（实际调用名）")
    model_id: str | None = Field(
        default=None,
        description=(
            "当前模型的引用词（∈ providers[].models 的 id；不可用时 None）。"
            "前端的选择态 / 文案匹配以它为准。"
        ),
    )
    provider_name: str | None = Field(
        default=None,
        description="当前模型的 provider 名（运行期事实；未取到时 None）",
    )
    model_display_name: str | None = Field(
        default=None,
        description="当前模型的展示名（未声明 / 空串 = None，前端回落 model）",
    )
    api_url: str = Field(description="API 基础 URL")
    tools: list[str] = Field(description="已启用的工具名称列表")
    context_window_tokens: int = Field(description="上下文窗口大小")
    keep_recent_tokens: int = Field(description="生效压缩保留区大小")
    thinking: bool = Field(description="thinking 模式是否开启")
    reasoning_effort: str | None = Field(
        default=None, description=f"推理力度: {REASONING_EFFORT_VALUES}"
    )
    yolo: bool = Field(description="yolo 模式是否开启")
    skills_info: str = Field(description="供展示的 skills/rules 信息")
    skills: list[str] = Field(description="已加载的技能名称")
    rules: list[str] = Field(description="已加载的规则文件路径")
    system_prompt: str = Field(description="完整系统提示词")


class ResolvedAgent(AgentConfigurationInfo):
    """POST /api/agent/resolve 响应。"""

    template_name: str = Field(description="实际解析到的 agent 模板名")
