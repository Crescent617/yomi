"""yomi 编排 sdk：shell 工具 python 模式（`interpreter="python"`）下注入，
让编排脚本以 `from yomi import tools` 直接调用 registry 工具（内核/ext/MCP）。

设计约束（docs/design/code-mode.md 触发候选规格）：
- 同步顺序调用——并发省墙钟不省 token，顺序在超时内无压力；
- 黑名单 `agent`：子代理必须对话顶层调用，保成本逐项可见；
- fail-closed：无 YOMI_SESSION_ID 直接报错（sdk 只在 yomi 子进程注入
  环境里可用，顶层交互式 python 里 import 也会立刻说明原因）。
"""

from __future__ import annotations

import json
import os
import subprocess

__all__ = ["tools", "ToolError"]

# 编排程序不持有的能力：子代理每次调用是一次完整 LLM 运行，必须
# 逐项暴露在事件流上（stream is reality），不允许藏进脚本循环。
_BLOCKED = {"agent"}


class ToolError(RuntimeError):
    """工具调用失败。kind: denied（权限拒绝/审批超时）| error。"""

    def __init__(self, tool: str, kind: str, message: str):
        self.tool = tool
        self.kind = kind
        super().__init__(f"[{kind}] {tool}: {message}")


def _call(tool: str, kwargs: dict):
    session = os.environ.get("YOMI_SESSION_ID")
    if not session:
        raise ToolError(
            tool,
            "error",
            "YOMI_SESSION_ID not set — the yomi sdk only works inside a "
            "yomi shell tool run (interpreter='python')",
        )
    proc = subprocess.run(
        ["yomi", "tool", "call", tool, json.dumps(kwargs), "--format", "json"],
        capture_output=True,
        text=True,
    )
    try:
        envelope = json.loads(proc.stdout)
    except json.JSONDecodeError:
        raise ToolError(
            tool,
            "error",
            f"yomi tool call exited {proc.returncode} without a JSON envelope: "
            f"{proc.stderr.strip()[:300]}",
        ) from None
    if envelope.get("ok"):
        if envelope.get("output_json") is not None:
            return envelope["output_json"]
        return envelope.get("output_text", "")
    kind = envelope.get("error_kind") or "error"
    detail = envelope.get("error") or "unknown failure"
    if envelope.get("input_schema") and kind == "error":
        detail += f"\ninput schema: {json.dumps(envelope['input_schema'])}"
    raise ToolError(tool, kind, detail)


class _Tools:
    """registry 工具的惰性代理：`tools.<name>(**kwargs)`。

    属性在首次访问时绑定（registry 是动态的，ext/MCP 工具运行时才有），
    名字不存在时 yomi tool call 的报错会带可用线索，模型一轮自纠。
    """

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
        call.__doc__ = f"yomi tool call {name} -- see `yomi doc tools` or tool_search."
        return call

    def __repr__(self) -> str:  # pragma: no cover - 展示用
        return "<yomi.tools (lazy registry proxy)>"


tools = _Tools()
