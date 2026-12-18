# tool 契约

相关：`yomi doc extensions`（总览）。

## 目录布局

目录即注册表，执行位即开关，无 reload：会话 spawn 时扫描 `$YOMI_DATA_DIR/tools/` 合并快照（新会话或 respawn 生效，`/clear` 不刷新）。

```text
$YOMI_DATA_DIR/tools/<名>/  # 如 stock_quote；跟随符号链接
├── tool.json  # 清单（manifest）
└── run        # 入口（执行位 = 开关）
```

- 目录名即工具名（manifest 无 `name`）：字母开头、`[a-zA-Z0-9_-]`、≤64 字符。撞已注册工具名让位（warn），命中 `tool_blocklist` 配置也跳过。
- 跳过：`.` 开头目录、非法名、`tool.json` 读取/解析失败、`run` 缺失/无执行位（无执行位记 debug，其余记 warn）。

## tool.json

| 字段 | 必填 | 说明 |
|---|---|---|
| `desc` | 是 | 工具描述，原文进模型工具表 |
| `schema` | 是 | 参数 JSON Schema，原样透传 provider |
| `level` | 否 | 审批级别 `safe/caution/dangerous`，缺省 `caution`（超过会话自动批准阈值时走审批卡） |
| `timeout_secs` | 否 | 超时秒数（非负整数），缺省 60，钳到 1–600 |

## 调用契约

每次独立 spawn 一次 `run`（可并发；跨调用状态用 `YOMI_STATE_DIR`），进程 cwd = 会话工作目录，stdin 写完即关闭。

- stdin：单行 compact JSON `{"v":1,"event":"tool","session_id":"sess_…","cwd":"/work/dir","tool_name":"stock_quote","args":{…}}`（`v` 当前 1，`args` 参数原始 JSON，不校验不裁剪）。
- exit 0：stdout 作结果（图片 marker 见 `yomi doc tools 图片`）。超 `max_tool_output_length` 落盘 `<data_dir>/run/tool_outputs/<session_id>/<call_id>-<message_id>.txt`（随会话 GC），上下文留头尾附 `Full output: <路径>`（写盘失败无路径）；非零错误超限同样落盘截断。
- 非零（含信号终止）/超时/spawn 失败 fail-closed（与 `pre_tool_use` 的 fail-open 相反），取消同样返回 tool error；stdout 均丢弃。格式为 `[ext:<名>] <正文>`（模型上下文文本加 `Error: ` 前缀）：
  - `<正文>`：非零 `exited with code <N>`、信号终止 `terminated by signal`、超时 `timed out after <S>s`（`<S>` 为生效的 `timeout_secs`）；这三种 stderr trim 非空时追加 `: <stderr>`（截 2000 字符补 `…`），空则不拼冒号。
  - spawn/wait 引擎故障 `<引擎错误>`、取消 `cancelled`：无 stderr 后缀。
- 超时进程组先 SIGTERM（3s 宽限）后 SIGKILL，取消宽限 1s（unix setsid 进程组，Windows Job 强杀；另有收割与排空宽限）；stdout/stderr 各捕获 ≤64KB（头尾各 32KB，超出丢中间）。

## 环境变量

| env | 值 | 用途 |
|---|---|---|
| `YOMI_EVENT` | `tool` | 一脚本多用途时分辨 |
| `YOMI_SESSION_ID` | 同 stdin `session_id` | 回连 CLI（`yomi session cat -s "$YOMI_SESSION_ID"` 等） |
| `YOMI_DATA_DIR` | 数据目录 | 定位资产（`<data_dir>/bin` 进 PATH） |
| `YOMI_STATE_DIR` | `<data_dir>/state/tools/<名>/` | 持久状态目录（调用前创建，失败不致命） |

## 图片回传

exit 0 时在 stdout 打印顶格独占一行 `yomi://image/<路径>` 交图给模型（shell 工具同协议）：

- 行首不能有任何字符（含空白），无 caption；路径为行尾原文（除 `\r` 外不 trim/转义，空格/中文/`&`/`%` 均可），相对路径按 spawn 时 cwd 解析（chdir 过打绝对路径），支持 `~`。
- 按文件头识别 png/jpeg/gif/webp，单文件 ≤10MB；动图 GIF 拍平首帧；长边 >1568px 或像素 >115 万降采样，>5MB 转 JPEG 逐级重压（仍超则按加载失败处理）。
- marker 行原位换成说明文本并附图片给模型：超 10 张/次换 `[Image omitted: ...]`；加载失败不算工具失败，换 `[Image unavailable: <路径> | <原因>]`，模型可改用 read/shell。
- 旧版内核把 marker 当普通文本路径，模型可自行 read；`desc` 声明返回图片可让模型预期上下文增长。
