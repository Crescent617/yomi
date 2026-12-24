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

工具的返回形状以各自 desc 的 Returns 行为准（脚本里 `tools.help(name)`
可查，见下）；通用规则：JSON 输出→解析值，否则→str。

设计约束（docs/design/code-mode.md）：
- `tools.<name>(**kwargs)` 同步调用；宽扇出用
  `tools.map(call, items, concurrency=4)`（线程池，顺序无关的结果集）；
- 传输：顺序调用走 `yomi tool serve` 常驻通道（一条进程复用 wire
  连接，免每调用 fork+握手）；通道不可用自动退回每调用 subprocess，
  行为不变；`tools.map` 恒走多进程并发（通道是顺序一问一答）。
  环境变量 `YOMI_TOOL_SERVE=off` 可禁用通道（调试逃生门）；
- 黑名单 `agent`：子代理必须对话顶层调用，保成本逐项可见；
- fail-closed：无 YOMI_SESSION_ID 直接报错（sdk 只在 yomi 子进程注入
  环境里可用，顶层交互式 python 里 import 也会立刻说明原因）。
"""

from __future__ import annotations

import json
import os
import subprocess
import threading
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


class _ChannelDead(RuntimeError):
    """serve 通道已死（进程退出/EOF/非 JSON 响应）：调用方应降级到
    subprocess 路径。与 ToolError（工具真失败）区分——后者是信封里
    的 ok:false，不触发传输降级。"""


class _Channel:
    """`yomi tool serve` 常驻通道：一条进程 + 一条 wire 连接复用
    整条脚本的顺序调用，免每调用 fork+握手（顺序多跳循环的主优化）。

    锁内严格一问一答（serve 端顺序执行），tools.map 不走这里——并发
    靠 subprocess 多进程。通道死后一次性降级：本进程内不再重开
    （CLI 二进制定死，重开没有新信息），退回 subprocess 行为不变。
    """

    def __init__(self, yomi: str):
        self._proc = subprocess.Popen(
            [yomi, "tool", "serve"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            # stderr 继承：serve 自己的诊断落 run 日志可查，不混进
            # 协议流（stdout 逐行信封是唯一的机读面）。
            text=True,
            encoding="utf-8",
        )
        self._lock = threading.Lock()

    def call(self, tool: str, kwargs: dict) -> Any:
        with self._lock:
            if self._proc.poll() is not None:
                raise _ChannelDead(f"serve exited {self._proc.returncode}")
            assert self._proc.stdin is not None and self._proc.stdout is not None
            try:
                self._proc.stdin.write(
                    json.dumps({"name": tool, "arguments": kwargs}) + "\n"
                )
                self._proc.stdin.flush()
                line = self._proc.stdout.readline()
            except (BrokenPipeError, OSError) as e:
                raise _ChannelDead(f"serve pipe broken: {e}") from None
            if not line:
                raise _ChannelDead("serve closed the channel (daemon restarted?)")
            try:
                return json.loads(line)
            except json.JSONDecodeError as e:
                raise _ChannelDead(
                    f"serve returned non-JSON: {line.strip()[:300]!r} ({e})"
                ) from None

    def close(self) -> None:
        try:
            if self._proc.stdin is not None:
                self._proc.stdin.close()
        except OSError:
            pass
        try:
            self._proc.terminate()
            self._proc.wait(timeout=5)
        except (OSError, subprocess.TimeoutExpired):
            pass


_channel: _Channel | None = None
_channel_lock = threading.Lock()
_channel_disabled = False


def _channel_get(yomi: str) -> _Channel | None:
    global _channel, _channel_disabled
    if _channel_disabled:
        return None
    with _channel_lock:
        if _channel is None:
            try:
                _channel = _Channel(yomi)
            except OSError:
                _channel_disabled = True
                return None
        return _channel


def _channel_drop() -> None:
    global _channel, _channel_disabled
    with _channel_lock:
        if _channel is not None:
            _channel.close()
            _channel = None
        _channel_disabled = True


def _serve_enabled() -> bool:
    return os.environ.get("YOMI_TOOL_SERVE", "").lower() not in ("0", "off", "false")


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
    if _serve_enabled():
        ch = _channel_get(yomi)
        if ch is not None:
            try:
                envelope = ch.call(tool, kwargs)
                # 连接层失败（daemon 重启瞬态）serve 用独立 kind 标记：
                # 丢弃通道走 subprocess 重连重试，不得伪装成工具失败。
                if envelope.get("error_kind") == "rpc_unavailable":
                    raise _ChannelDead(envelope.get("error") or "rpc unavailable")
                return _unwrap(tool, envelope)
            except _ChannelDead:
                _channel_drop()  # 本进程退回 subprocess，行为不变
    return _call_subprocess(tool, kwargs, yomi)


def _call_subprocess(tool: str, kwargs: dict, yomi: str | None = None) -> Any:
    """每调用 fork 一个 CLI 的原始路径：并发安全（tools.map 靠它），
    也是通道不可用时的降级终点。返回解包后的值，失败抛 ToolError。"""
    session = os.environ.get("YOMI_SESSION_ID")
    if not session:
        raise ToolError(
            tool,
            "error",
            "YOMI_SESSION_ID not set — the yomi sdk only works inside a "
            "yomi run_code tool call",
        )
    yomi = yomi or os.environ.get("YOMI_EXE") or "yomi"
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
            f"stdout={proc.stdout.strip()[:300]!r} stderr={proc.stderr.strip()[:300]!r}"
            " — this is an infrastructure failure, not a tool rejection; "
            "retrying with the same arguments is safe",
        ) from None
    return _unwrap(tool, envelope)


def _unwrap(tool: str, envelope: dict) -> Any:
    """信封 → 返回值或 ToolError。两种传输共用（通道/serve 与
    subprocess 的行为契约必须一致）。"""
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
            payload = envelope["output_json"]
            # 业务负载自带 truncated 标记（glob 的 script 契约）时，
            # 截断子集对程序同样是数据损坏，与信封层同一原则。只认
            # glob：MCP/ext 工具可能把 truncated 当普通业务字段。
            if (
                tool == "glob"
                and isinstance(payload, dict)
                and payload.get("truncated") is True
            ):
                raise ToolError(
                    tool,
                    "error",
                    "tool returned truncated=true: the payload is an "
                    "incomplete subset — narrow the call (limit/path/pattern) "
                    "and retry",
                )
            return payload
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

    def help(self, name: str) -> dict:
        """查工具契约：返回 {"name", "description", "input_schema"}——
        写主逻辑前先看返回形状与参数（pi codemode describeTool 同款
        发现模式）。未知工具抛 ToolError。"""
        session = os.environ.get("YOMI_SESSION_ID")
        if not session:
            raise ToolError(
                name,
                "error",
                "YOMI_SESSION_ID not set — the yomi sdk only works inside a "
                "yomi run_code tool call",
            )
        yomi = os.environ.get("YOMI_EXE") or "yomi"
        try:
            proc = subprocess.run(
                [yomi, "tool", "describe", name],
                capture_output=True,
                text=True,
            )
        except OSError as e:
            raise ToolError(name, "error", f"cannot run `{yomi} tool describe`: {e}") from None
        try:
            info = json.loads(proc.stdout)
        except json.JSONDecodeError:
            raise ToolError(
                name,
                "error",
                f"yomi tool describe failed: {proc.stderr.strip()[:300]!r}",
            ) from None
        if info.get("name") != name or "description" not in info:
            raise ToolError(name, "error", f"unexpected describe response: {str(info)[:200]}")
        return info

    def map(
        self,
        call: Callable[..., Any],
        items: Iterable[dict],
        concurrency: int = 4,
    ) -> list:
        """宽扇出：对每项 dict 并发执行 call(**item)，返回结果列表
        （顺序与 items 一致）。只用于彼此独立、顺序无关的批量调用；
        写操作和有序依赖保持顺序调用。

        yomi 工具 callable（tools.<name>）恒走 subprocess 多进程——
        serve 通道是顺序一问一答，并发必须靠进程并行。"""
        # 上界防 fork 洪峰：concurrency 直接变 CLI 进程数砸向同一 socket。
        workers = min(max(1, concurrency), 16)
        name = getattr(call, "_yomi_tool", None)
        if name is not None:
            # 通道并发度为 1，map 的并发语义只能靠多进程兑现。
            fn = lambda kw: _call_subprocess(name, kw)  # noqa: E731
        else:
            fn = call
        with ThreadPoolExecutor(max_workers=workers) as pool:
            return list(pool.map(fn, items))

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
        # map 靠这个标记识别 yomi 工具 callable，绕过顺序通道走多进程。
        call._yomi_tool = name
        call.__doc__ = (
            f"yomi tool `{name}` — call with keyword args; errors raise "
            "ToolError carrying input_schema when the args were invalid."
        )
        return call

    def __repr__(self) -> str:  # pragma: no cover - 展示用
        return "<yomi.tools (lazy registry proxy)>"


tools = _Tools()
