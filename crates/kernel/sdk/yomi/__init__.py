"""yomi 编排 sdk：run_code 工具（及 shell 里手调 yomi tool call）下注入，
让编排脚本以 `tools.<name>(**kwargs)` 直接调用 registry 工具（内核/ext/MCP）。

信封契约（`yomi tool call --format json` 的返回，tools.* 已按此处理）：
    ok            bool   — 成功 True；失败时看 error/error_kind
    output_text   str    — 工具输出原文（截断时保留首尾）
    output_json   any    — stdout 恰为 JSON 时的解析结果；
                            **为 null 时必须回退 output_text**（输出不是
                            JSON，或已被截断——此时它绝不是 `{}`/`[]`）
    truncated     bool   — True 时全文在 full_output_path
    error_kind    str    — 失败时："denied"（权限拒绝/审批超时）| "error"
    input_schema  object — 失败时带上，改参数重试用

常见工具返回形状（tools.<name> 的返回值；拿不准时按「JSON→解析值，
否则→str」推，或故意少传参数看报错里的 schema）：
    read(path=...)        str      文件文本
    grep/glob             str      换行分隔的匹配清单（纯文本，逐行解析）
    cron(action="list")   list     job dict 列表（字段见报错 schema/文档）
    write/edit            str      结果说明文本
    tool_search(query=)   str      名字+首行描述清单（激活下轮生效）

设计约束（docs/design/code-mode.md）：
- `tools.<name>(**kwargs)` 同步调用；宽扇出用
  `tools.map(call, items, concurrency=4)`（线程池，顺序无关的结果集）；
- 黑名单 `agent`：子代理必须对话顶层调用，保成本逐项可见；
- fail-closed：无 YOMI_SESSION_ID 直接报错（sdk 只在 yomi 子进程注入
  环境里可用，顶层交互式 python 里 import 也会立刻说明原因）。
"""

from __future__ import annotations

import json
import os
import subprocess
from concurrent.futures import ThreadPoolExecutor
from typing import Any, Callable, Iterable

__all__ = ["tools", "ToolError"]

# 编排程序不持有的能力：子代理每次调用是一次完整 LLM 运行，必须
# 逐项暴露在事件流上（stream is reality），不允许藏进脚本循环。
_BLOCKED = {"agent"}


class ToolError(RuntimeError):
    """工具调用失败。kind: denied（权限拒绝/审批超时）| error。"""

    def __init__(self, tool: str, kind: str, message: str):
        self.tool = tool
        self.kind = kind
        super().__init__(f"[{kind}] {tool}: {message.strip()}")


def _call(tool: str, kwargs: dict) -> Any:
    session = os.environ.get("YOMI_SESSION_ID")
    if not session:
        raise ToolError(
            tool,
            "error",
            "YOMI_SESSION_ID not set — the yomi sdk only works inside a "
            "yomi run_code tool call",
        )
    # 同版本 CLI 优先（daemon 注入的自身路径）；PATH 解析作回退——
    # 但 PATH 上的 yomi 可能是旧版 GUI app，子命令缺失时错误信息会
    # 如实暴露，不静默。不加 timeout：审批卡可能等用户数分钟。
    yomi = os.environ.get("YOMI_EXE") or "yomi"
    try:
        proc = subprocess.run(
            [yomi, "tool", "call", tool, json.dumps(kwargs), "--format", "json"],
            capture_output=True,
            text=True,
        )
    except OSError as e:
        raise ToolError(tool, "error", f"cannot run `{yomi} tool call`: {e}") from None
    try:
        envelope = json.loads(proc.stdout)
    except json.JSONDecodeError:
        raise ToolError(
            tool,
            "error",
            f"yomi tool call exited {proc.returncode} without a JSON envelope: "
            f"stdout={proc.stdout.strip()[:300]!r} stderr={proc.stderr.strip()[:300]!r}",
        ) from None
    if envelope.get("ok"):
        # 截断 = 数据损坏：design 明确「对程序截断是数据损坏」，静默把
        # 半截 output_text 喂进脚本的汇总逻辑比直接失败更糟。
        if envelope.get("truncated"):
            full = envelope.get("full_output_path") or "(path unavailable)"
            raise ToolError(
                tool,
                "error",
                f"output truncated; full output at {full} — narrow the call "
                "or raise the budget",
            )
        # output_json 为 null = 输出不是 JSON 或已截断：回退 output_text。
        # 绝不把 null 当合法业务值（静默全 0 类错误的根因防线）。
        if envelope.get("output_json") is not None:
            return envelope["output_json"]
        return envelope.get("output_text", "")
    kind = envelope.get("error_kind") or "error"
    detail = envelope.get("error") or "unknown failure"
    schema = envelope.get("input_schema")
    if schema and kind == "error":
        detail += f"\ninput schema: {json.dumps(schema)}"
    raise ToolError(tool, kind, detail)


class _Tools:
    """registry 工具的惰性代理：`tools.<name>(**kwargs)`。

    属性在首次访问时绑定（registry 是动态的，ext/MCP 工具运行时才有），
    名字不存在时 yomi tool call 的报错会带可用线索，模型一轮自纠。
    """

    def map(
        self,
        call: Callable[..., Any],
        items: Iterable[dict],
        concurrency: int = 4,
    ) -> list:
        """宽扇出：对每项 dict 并发执行 call(**item)，返回结果列表
        （顺序与 items 一致）。只用于彼此独立、顺序无关的批量调用；
        写操作和有序依赖保持顺序调用。"""
        # 上界防 fork 洪峰：concurrency 直接变 CLI 进程数砸向同一 socket。
        workers = min(max(1, concurrency), 16)
        with ThreadPoolExecutor(max_workers=workers) as pool:
            return list(pool.map(lambda kw: call(**kw), items))

    def __getattr__(self, name: str):
        if name in _BLOCKED:
            raise ToolError(
                name,
                "error",
                "subagent must be called at the conversation top level, "
                "not from inside a script",
            )

        def call(**kwargs):
            return _call(name, kwargs)

        call.__name__ = name
        call.__doc__ = (
            f"yomi tool `{name}` — call with keyword args; errors raise "
            "ToolError carrying input_schema when the args were invalid."
        )
        return call

    def __repr__(self) -> str:  # pragma: no cover - 展示用
        return "<yomi.tools (lazy registry proxy)>"


tools = _Tools()
