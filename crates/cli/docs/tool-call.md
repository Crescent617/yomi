# tool call（程序式工具调用）

相关：`yomi doc cron`、`yomi doc sessions`。

在 Agent 循环外代表某个 session 执行工具（内核/ext/MCP 皆可），供脚本与 shell 编排批量/多跳任务。session 绑定 fail-closed：必须 `--session <id>` 或 `$YOMI_SESSION_ID`（shell 工具子进程已注入），两者皆无拒绝执行。

## call

```
yomi tool call <name> '<json>' [--format text|json] [--session <id>]
```

- `text`（默认）：stdout 原样输出；exit code `0` 成功 / `1` 工具错误 / `2` 权限拒绝 / `3` 截断 / `4` 调用不成立；失败原因走 stderr。
- `json`：信封。关键字段：`ok`、`output_text`、`output_json`（stdout 恰为 JSON 时的解析值；为 null 时回退 output_text）、`truncated` + `full_output_path`（超出 1 MiB 时全文落盘）、`error_kind`（denied|error）、`error`、`input_schema`（失败时带上，改参数自纠）。
- 脚本内直接按名调用，不受 deferred 声明态影响。

## describe / serve

- `yomi tool describe <name>`：查工具的 desc 与输入 schema（写脚本前确认参数形状）。
- `yomi tool serve`：常驻模式，stdin 逐行 `{"name","arguments"}`、stdout 逐行 JSON 信封；整条脚本复用一次进程与连接，省掉逐调用启动开销。行 JSON 协议，任何语言 subprocess + 管道可用。

## 嵌套语义

脚本或 CLI 发起的调用完全静默：不发 tool event、不落 transcript，结果只回调用方。shell 工具子进程已注入 `$YOMI_SESSION_ID`，脚本里直接 `yomi tool call ...` 即可。

## 示例

```bash
# 循环读取并汇总（bash + jq）
total=0
for f in data/*.txt; do
  n=$(yomi tool call read "{\"path\":\"$f\"}" --format json | jq -r '.output_text' | grep -c TODO)
  total=$((total + n))
done
echo "TODO total: $total"
```
