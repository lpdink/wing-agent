# wing/gateway/projection.py — 领域对象 → 协议响应模型的投影

"""Session / Setting API 端点响应的投影——领域对象 → 协议模型。

``/api/session/info`` 与 ``/api/session/branches`` 的响应要读 session 的内部件
（agent 运行时状态 / 上下文统计 / skills / system prompt / 分支候选）：投影集中在
这里，路由只做「参数校验 → 调 runtime → 构造响应」，不再穿透 ``session.agent.*``。
投影是纯读——不修改 session 状态。

Setting API 的部分同理：``config.SettingNode`` → ``SettingNodeProto``、
``config.ConfigProblem`` → ``SettingProblem``、``document.SecretState`` → 协议
``SecretState``、``runtime.SettingsApplyResult`` → ``SettingsSetResponse``。
领域类型住 L3、wire 类型住 L4，**这里是唯一的转换点**（照 ``_model_detail`` 的既有模式）。
"""

from __future__ import annotations

from collections.abc import Sequence
from typing import Any

from wing.config import ConfigProblem, SettingGroup, SettingNode
from wing.config.document import SecretState as SecretStateDomain
from datetime import datetime

from wing.event.query_response import BranchTargetInfo
from wing.gateway.protocol import (
    BranchesResponse,
    ContextStatsInfo,
    ReloadResponse,
    ReloadResultItem,
    ResolvedAgent,
    SecretState as SecretStateProto,
    SessionInfoResponse,
    SettingChoice,
    SettingGroupProto,
    SettingNodeProto,
    SettingProblem,
    SettingsSchemaResponse,
    SettingsSetResponse,
    WakeInfo,
)
from wing.runtime import SettingsApplyResult
from wing.session import AgentConfiguration, Session
from wing.system import ReloadResult
from wing.wake import WakeTrigger


def _project_agent_configuration(agent: AgentConfiguration) -> dict[str, Any]:
    return {
        "model": agent.model,
        "model_id": agent.model_id,
        "provider_name": agent.provider_name,
        "model_display_name": agent.model_display_name,
        "api_url": agent.api_url,
        "thinking": agent.thinking,
        "reasoning_effort": agent.reasoning_effort,
        "yolo": agent.yolo,
        "tools": agent.tools,
        "context_window_tokens": agent.context_window_tokens,
        "keep_recent_tokens": agent.keep_recent_tokens,
        "system_prompt": agent.system_prompt,
        "skills_info": agent.skills_info,
        "skills": agent.skills,
        "rules": agent.rules,
    }


def build_resolved_agent(
    template_name: str, agent: AgentConfiguration
) -> ResolvedAgent:
    return ResolvedAgent(
        template_name=template_name, **_project_agent_configuration(agent)
    )


def build_session_info(session: Session) -> SessionInfoResponse:
    """GET /api/session/info 响应——session 运行时状态快照。"""
    status = session.agent.get_status()
    cm = session.agent.context_manager
    compactor = cm.compactor
    skills, rules = cm.get_resource_declarations()
    agent = AgentConfiguration(
        model=status["model"],
        model_id=session.model_id,
        provider_name=session.agent.provider_name,
        model_display_name=session.agent.model_display_name,
        api_url=status["api_url"],
        thinking=status["thinking"],
        reasoning_effort=status["reasoning_effort"],
        yolo=session.agent.yolo,
        tools=status["tools"],
        context_window_tokens=status["context_window_tokens"],
        keep_recent_tokens=compactor.keep_recent_tokens if compactor else 0,
        system_prompt=cm.system_prompt.content or "",
        skills_info=cm.get_skills_info(),
        skills=skills,
        rules=rules,
    )
    return SessionInfoResponse(
        **_project_agent_configuration(agent),
        template_name=session.template_name,
        total_tokens=status["total_tokens"],
        session_name=session.session_name,
        workdir=session.session_workspace,
        parent_session_id=session.parent_session_id,
        last_turn_end=session.last_turn_end,
        last_turn_subtype=session.last_turn_subtype,
        status=session.status,
        context_stats=ContextStatsInfo(
            message_count=status["message_count"],
            total_tokens=status["total_tokens"],
        ),
        tags=session.tags,
        tag_meta=session.tag_meta,
        usage=session.usage,
    )


def build_session_branches(session: Session) -> BranchesResponse:
    """GET /api/session/branches 响应——可回退 / 分叉的消息节点。"""
    raw_targets = session.agent.context_manager.get_branch_targets()
    targets = [BranchTargetInfo(**t) for t in raw_targets]
    return BranchesResponse(targets=targets)


# ============================================================
# Setting API
# ============================================================


def build_settings_node(node: SettingNode) -> SettingNodeProto:
    """catalog 节点 → wire 节点（递归；字段 1:1，不做语义加工）。"""
    return SettingNodeProto(
        key=node.key,
        path=node.path,
        title=node.title,
        doc=node.doc,
        notes=list(node.notes),
        example=node.example,
        order=node.order,
        kind=node.kind,
        required=node.required,
        nullable=node.nullable,
        default=node.default,
        has_default=node.has_default,
        min=node.min,
        max=node.max,
        exclusive_min=node.exclusive_min,
        exclusive_max=node.exclusive_max,
        min_length=node.min_length,
        pattern=node.pattern,
        choices=[SettingChoice(value=c.value, doc=c.doc) for c in node.choices],
        min_items=node.min_items,
        max_items=node.max_items,
        secret=node.secret,
        apply=node.apply,
        editable=node.editable,
        deprecated=node.deprecated,
        section=node.section,
        section_doc=node.section_doc,
        children=[build_settings_node(child) for child in node.children],
        element=build_settings_node(node.element) if node.element else None,
        variants=(
            [build_settings_node(v) for v in node.variants]
            if node.variants is not None
            else None
        ),
        summary_fields=list(node.summary_fields),
        value_hint=node.value_hint,
    )


def build_settings_schema(
    catalog: SettingNode,
    *,
    version: str,
    config_path: str,
    groups: Sequence[SettingGroup] = (),
) -> SettingsSchemaResponse:
    """GET /api/settings/schema 响应——目录树 + 业务分组 + 网关版本 + 文件绝对路径。

    ``groups`` 来自 ``config.build_groups()``（顺序即界面顺序）；前端左列锚点只认它。
    """
    return SettingsSchemaResponse(
        version=version,
        root=build_settings_node(catalog),
        config_path=config_path,
        groups=[
            SettingGroupProto(
                id=group.id,
                title=group.title,
                doc=group.doc,
                members=list(group.members),
            )
            for group in groups
        ],
    )


def build_settings_problem(problem: ConfigProblem) -> SettingProblem:
    """``ConfigProblem`` → wire 问题（``kind`` 序列化为 enum 的 value 字符串）。"""
    return SettingProblem(
        path=problem.path,
        kind=problem.kind.value,
        message=problem.message,
        hint=problem.hint,
    )


def build_settings_secret_states(
    states: dict[str, SecretStateDomain],
) -> dict[str, SecretStateProto]:
    """密文状态表 → wire 形状（键 = 规范路径）。"""
    return {
        path: SecretStateProto(state=state.state, hint=state.hint)
        for path, state in states.items()
    }


def build_reload_response(result: ReloadResult) -> ReloadResponse:
    """``ReloadResult`` → wire 形状（``/api/system/reload`` 与保存回执共用的唯一投影）。

    形状由 protocol 冻结：加一个回执字段只改这里。
    """
    return ReloadResponse(
        ok=result.ok,
        results=[
            ReloadResultItem(name=item.name, ok=item.ok, detail=item.detail)
            for item in result.items
        ],
    )


def build_settings_apply_response(result: SettingsApplyResult) -> SettingsSetResponse:
    """``SettingsApplyResult`` → POST /api/settings/set 的回执。"""
    return SettingsSetResponse(
        ok=result.ok,
        fingerprint=result.fingerprint,
        problems=[build_settings_problem(p) for p in result.problems],
        changed=list(result.changed),
        restart_required=list(result.restart_required),
        reload=(
            build_reload_response(result.reload) if result.reload is not None else None
        ),
        setup_mode_exited=result.setup_mode_exited,
        backup_path=result.backup_path,
        warnings=list(result.warnings),
    )


def build_wake_info(trigger: WakeTrigger) -> WakeInfo:
    """``WakeTrigger`` → wire 形状（时间从 epoch 毫秒投影成本地 naive ISO）。

    与 ``last_turn_end`` / 链记录的 ``ts`` 同一口径：人可读、无时区后缀（就是网关宿主的本地
    时间）；库里的毫秒值是唯一事实，投影每次现算。
    """
    return WakeInfo(
        id=trigger.id,
        kind=trigger.kind,
        target_session_id=trigger.target_session_id,
        source_session_id=trigger.source_session_id,
        on_events=trigger.on_events,
        spec=trigger.spec,
        prompt=trigger.prompt,
        state=trigger.state,
        fire_count=trigger.fire_count,
        last_fire_at=_iso(trigger.last_fire_at_ms),
        last_error=trigger.last_error,
        created_at=_iso(trigger.created_at_ms),
        next_fire_at=_iso(trigger.next_fire_at_ms),
    )


def _iso(ms: int | None) -> str | None:
    """epoch 毫秒 → 本地 naive ISO（``None`` 原样透传）。"""
    if ms is None:
        return None
    return datetime.fromtimestamp(ms / 1000).isoformat()
