# code mode（程序式工具编排）

相关：`yomi doc cron`、`yomi doc sessions`。

shell/run_code 工具写脚本批量编排 registry 工具（内核/ext/MCP）的参考。设计全文见仓库 `docs/design/code-mode.md`；本文是使用者视角的速查。

## 什么时候编排

批量/多跳/大输出才写脚本（中间结果不过 model context）；一两次调用直接调工具更省（脚本本身的成本对小任务是负收益）。

## run_code 工具

显式信任开关：`[features] run_code = true` 或 `YOMI_ENABLE_RUN_CODE=true` 才注册（不受 `features.all` 覆盖）。开关只隔离本工具——`yomi tool call` CLI 是通用原语，不受此门控。

```json
{"source": "<python 源码>"}
```

- 源码落临时文件后由系统 python3 执行；stdout/stderr/超时/后台与 shell 工具同一套语义，信任级也相同（无沙箱）。
- registry 工具**零 import 注入**：`tools.<name>(**kwargs)` 直用（`from yomi import tools` 等价）；`python -S` 会跳过注入，需显式 import。
- 黑名单：`tools.agent` 被禁——子代理必须对话顶层调用（成本逐项可见）。

## yomi tool call（两种模式共同的底层）

```
yomi tool call <name> '<json>' [--format text|json] [--session <id>]
```

- session 缺省 `$YOMI_SESSION_ID`（shell/run_code 子进程已注入）；两者皆无则拒绝（fail-closed）。
- `text`（默认）：stdout 原样输出，exit code `0` 成功 / `1` 工具错误 / `2` 权限拒绝 / `3` 截断 / `4` 调用不成立。
- `json`：信封。关键字段：`ok`、`output_text`、`output_json`（stdout 恰为 JSON 时的解析值；**为 null 时回退 output_text**，它不是 `{}`/`[]`）、`truncated` + `full_output_path`（超出 1 MiB 时全文落盘）、`error_kind`（denied|error）、`error`、`input_schema`（失败时带上，改参数自纠）。
- 工具发现：deferred 工具（如 cron）先 `tool_search` 激活；脚本内直接调不受声明态影响。

## sdk API（`yomi/__init__.py`）

- `tools.<name>(**kwargs)` → 返回 `output_json`（JSON 输出）或 `output_text`（str）；失败抛 `ToolError`（`.kind` = denied|error，消息含 input_schema）。
- `tools.map(call, items, concurrency=4)` → 并发批量（只用于彼此独立、顺序无关的调用；结果顺序与 items 一致）。
- 常见返回形状：`read`→str、`grep`/`glob`→结构化清单、`cron(action="list")`→job dict 列表。

## 示例

```python
import json

# 统计 30 个文件的关键词出现次数，只回汇总（glob 返回换行分隔文本，逐行解析）
listing = tools.glob(pattern="data/*.txt")
paths = [line for line in listing.splitlines() if line and not line.startswith("(")]
contents = tools.map(tools.read, [{"path": p} for p in paths])
counts = {
    p: sum(1 for line in c.splitlines() if "TODO" in line)
    for p, c in zip(paths, contents)
}
print(json.dumps({"total": sum(counts.values())}))
```
