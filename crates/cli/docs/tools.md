# tool 契约

相关：`yomi doc extensions`（总览）、`yomi doc hooks`。

文件系统注册，零配置文件：目录即注册表，执行位即开关。agent 会话 spawn 时扫描 `$YOMI_DATA_DIR/tools/` 合并进工具表（快照）——新会话 / idle respawn 后生效（`/clear` 沿用原工具表），无 reload。

## 目录布局

```
$YOMI_DATA_DIR/tools/stock_quote/
├── tool.json    # manifest
└── run          # 入口（执行位 = 开关；符号链接跟随）
```

目录名即工具名（manifest 无 name 字段）。命名约束：字母开头、仅 `[a-zA-Z0-9_-]`、≤ 64 字符——各 provider 的最紧交集。撞内建工具名时外挂让位（warn 日志跳过）。清单坏 / `run` 缺失 / 无执行位：跳过（配置坏 warn、开关关 debug）。

## tool.json

| 字段 | 必填 | 说明 |
|---|---|---|
| `desc` | ✓ | 工具描述，原文进模型工具表 |
| `schema` | ✓ | 参数 JSON Schema，原样透传 provider |
| `level` | | 审批级别 `safe` / `caution` / `dangerous`，缺省 `caution`（走审批卡） |
| `timeout_secs` | | 单次调用超时秒数，缺省 60，上限 600 |

## 调用契约

每次调用 spawn 一次 `run`：

- **stdin**：单行 compact JSON `{"v":1,"event":"tool","session_id":"sess_…","cwd":"/work/dir","tool_name":"stock_quote","args":{…}}`（`v` = spawn 契约版本；`args` = 模型给出的参数原始 JSON）
- **进程 cwd** = 会话工作目录
- **exit 0** → stdout 作工具结果（超过 `max_tool_output_length` 时先将捕获输出落盘到 `$YOMI_DATA_DIR/run/tool_outputs/<session_id>/`，上下文保留头尾并附 `Full output:` 路径；落盘随会话 GC 一并清理）
- **非零 / 超时 / spawn 失败** → fail-closed：stderr 以 `[ext:<名>]` 前缀作 tool error 喂回 agent（截 2000 字符）

超时按进程组 SIGKILL（setsid，后裔连坐）；stdout/stderr 捕获上限各 64KB。每次调用独立进程，无状态、天然并发；跨调用要留状态用 `YOMI_STATE_DIR`。

## 环境变量

| env | 值 | 用途 |
|---|---|---|
| `YOMI_EVENT` | `tool` | 一脚本多用途时分辨 |
| `YOMI_SESSION_ID` | 同 stdin | 回连 yomi（session cat/send 等） |
| `YOMI_DATA_DIR` | 数据目录 | 定位 yomi 资产 |
| `YOMI_STATE_DIR` | `<data_dir>/state/tools/<名>/` | 持久状态目录（缓存/留档），daemon 惰性创建 |

## 图片回传

脚本可把图片直接交给模型（不用打印路径让模型再 read）：在 stdout 打印一行 marker

```
yomi://image/<路径>
```

- 必须独占一行（行首不能有空白，无 caption 等后缀语法）；路径即行尾原文，空格/中文/`&`/`%` 都不用转义。
- 相对路径按本次调用的工作目录解析；脚本内部自己 chdir 过的，打印绝对路径。`~` 可用来指 home。
- 支持 png/jpeg/gif/webp，单文件 ≤10MB；动图 GIF 拍平首帧；超长边/超像素自动降采样（长边 ≤1568px）。
- 每次调用最多 10 张，超出的 marker 换成 `[Image omitted: ...]` 说明。
- 文件读不到不算工具失败：marker 行变成 `[Image unavailable: <路径> | <原因>]`，模型可据此改用 read/shell 自查。
- 老版本内核不认识 marker：模型看到的是一行文本路径，可自行 read，协议向后兼容。
- shell 工具同协议（任何命令都能用）；desc 里声明"本工具返回图片"可让模型对 context 增长有预期。

## 示例

yomi 仓库 `examples/tools/stock_quote/`（python3，约 20 行：读 stdin JSON → 取 `args.symbol` → 输出结果）。
