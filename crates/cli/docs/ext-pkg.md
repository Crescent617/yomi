# 扩展包契约（ext-pkg）

相关：`yomi doc extensions`、`yomi doc mcp`、`yomi doc cron`。

## 命令与安装源

扩展包 = 目录 + `ext.toml`，把 cron/hooks/bin/snippets/mcp 作为一个单元安装卸载；落地后各资源仍按自身契约运行。子命令仅 `install`/`list`/`remove`（无 `update`，重装即更新），全经 daemon（须在跑）：

```bash
yomi extension install <来源> # 打印版本/hash 与各资源状态
yomi extension list           # name/version/health/desc/source/资源计数
yomi extension remove <名>
```

安装源：`owner/repo[/子目录][@ref]`、`https://github.com/...` 或本地目录（开发用；已存在本地目录优先按本地处理）。install 每次重新拉取源（不缓存源），实体复制到 `<data_dir>/extensions/<名>`，源变动须重装才生效。

## 包格式

```
<包根>/
├── ext.toml                # 唯一 manifest
├── mcp.toml                # 可选：MCP server 声明（见下文与 yomi doc mcp）
├── snippets/*.md           # 可选：SP 片段（按文件名排序）
├── prompts/*.txt           # 可选：message_file 素材
├── bin/<可执行文件>         # 可选：扁平文件挂进 <data_dir>/bin
├── scripts/*.sh            # 可选：init 等脚本（不上 PATH）
└── hooks/<point>/<entry>   # 可选：裸文件或 <名>/run 目录
```

子进程 PATH 已前置 `<data_dir>/bin`，cron/snippet 里直接写 bin 命令名；MCP `command` 不相对包目录解析（裸命令名走 PATH，含路径时按子进程工作目录解析），包内程序写 `${EXT_DIR}/...`（`${EXT_DIR}` 展开为已装插件目录绝对路径）。

### ext.toml

```toml
[ext]
name = "memory-system"   # 必填：小写字母开头 [a-z0-9-]，≤32 字符
version = "0.1.0"        # 必填非空白，≤64 字符
description = "..."      # 必填非空白，≤256 字符
init = "scripts/init.sh" # 可选：安装钩子（见 yomi doc ext-pkg init）

[[cron]] # 可选，≤256 条且条目名不重复；全名 ext:<扩展名>:<条目名>
name = "dream"         # 字母开头 [a-zA-Z0-9_-]，≤48 字符
schedule = "0 4 * * *" # 5–7 段本地时区（6 前导秒、7 带年），须有未来触发点
message_file = "prompts/dream.txt" # 与 message 恰好二选一；内容均 ≤64KB
# message = "内联文本"
# work_dir = "..."     # 可选：per-run 会话工作目录（进 session_template）
# precheck = "..."     # 可选：预检门命令
```

`init`/`message_file` 须为包内相对路径（拒绝对路径、`../` 越出包根及指出包外的 symlink）且为常规文件；`message`/`message_file` 内容均 ≤64KB，`message_file` 须 UTF-8（非 UTF-8 在 cron 收养时报错）。

### mcp.toml

可选：声明一个或多个 MCP server，工具默认 `exposure = "deferred"`（经 `tool_search` 激活），安装/卸载与热更生命周期见下文 install 第 8 步与 `yomi doc mcp`。全局 server 名：包内 1 个为已装目录名（忽略短名；经 install 安装时即扩展名 `ext.name`），多个为 `<目录名>-<短名>`。字段、`${VAR}`/`${EXT_DIR}`、权限与 `tool_search` 见 `yomi doc mcp`。

```toml
[servers.main]
command = "python3"
args = ["${EXT_DIR}/server.py"]
```

预校验（仅 install 在复制前执行，已装目录读取不跑；失败即拒绝安装、不动目标槽位与现有 MCP 连接，stdout 空、非零退出）：`mcp.toml` 须为跟随 symlink 后的常规文件（破损 symlink 或目录拒绝；合法 symlink 安装复制时物化为普通文件）、≤1 MiB、合法 UTF-8 TOML，`servers`/`mcp_servers`/`mcpServers` 三键恰好出现其一且为非空表（每项为表），顶层 `enabled` 若写须为 bool。单台字段错误（缺 `command`、坏 `url` 等）不在 install 硬拒，运行时记在该 server 的 `config_error`（`yomi mcp list` 查看），不影响其他 server。也可直接 `yomi mcp add <名> -- <cmd>`（或 `--url <URL>`）生成单 server 最小包并安装。

注意：`mcp.toml` 不经 symlink 挂载（与 `hooks/`、`bin/` 不同），而是随包目录整体复制到 `<data_dir>/extensions/<名>/mcp.toml`；运行时直接扫该目录，不查 `ext.lock`（手放目录同样会被扫到）。`mcp.toml` 计入 `yomi extension list` 的 health 哈希：手改已装 `mcp.toml` 不影响包归属与 `remove` 卸载，health 按哈希规则判定（普通 ≤1 MiB 常规文件改动标 `modified`、超 1 MiB 标 `oversized`、读取失败标 `unreadable`、目录哈希未变则仍为 `ok`，详见下文 health 表）。改后跑 `yomi mcp reload` 只更新运行配置、不改 health；恢复 health 须重跑 `install` 覆盖回源内容。

### init 安装钩子

声明了则每次 install/refresh 在已装目录执行（cwd = 包目录，须幂等）；环境同 yomi 子进程（`YOMI_DATA_DIR`，PATH 前置 `<data_dir>/bin`，无 `YOMI_SESSION_ID`）。脚本放 `scripts/` 勿放 `bin/`（`bin/` 进所有子进程 PATH）。

路径限 `[a-zA-Z0-9._/-]`、含 `/`（不能只写文件名走 PATH 查找）、≤1 MiB 且带执行位（缺执行位 shell 退出 126）。超时 120s 或非零退出 install 报错，修好重跑收敛。init 持注册表锁执行：脚本内勿调 `extension install/remove`（嵌套调用自锁至 120s 超时），期间其他扩展的 install/remove 也排队等待。

## install 语义

1. 拉取：GitHub `git clone --depth 1`（`@ref` 为 40 位 sha 时全量 clone + checkout），本地目录直接用；子目录源整仓 clone 只取子目录。clone 超时 3 分钟，落盘（含 `.git`）>512MB 或 >5 万文件即拒，失败不污染槽位。
2. 复制与槽位：单文件 ≤1 MiB、总 ≤256MB、≤1 万文件（跳过 `.git`；包内 symlink 解析到常规文件则物化，其余丢弃），超限即拒。先复制到 `.<名>.tmp` 再 swap 到 `extensions/<名>`（中断留 `.tmp` 下次清理）。空槽直接装；槽位已占且 `ext.lock` 有同名条目则原位刷新（hash 相同也刷新）；否则拒绝覆盖（手放或无条目残留）。`ext.lock` 损坏时 install 拒绝写入。manifest 与 `mcp.toml` 预校验均在复制前完成（规则见上文）。
3. 扫旧挂载：扫 `hooks/`、`bin/` 挂载树（不依赖旧名单），摘除文本目标精确指本包而新包未声明的 symlink（含中断残留）；指向不符不动。
4. 挂载：空位建 symlink（目标为 `<data_dir>/extensions/<名>/<相对路径>` 直接拼接的文本），已指向本包则跳过；被占用列全部冲突整体拒绝（已建不回滚，重跑收敛）。`.` 开头条目跳过；`bin` 只挂扁平常规文件（子目录跳过并 warn），无执行位仅记 warn 仍挂载。
5. init：按 `yomi doc ext-pkg init` 执行，失败整体报错。
6. cron 收养：不存在才创建；已存在且消息、会话模板或 `precheck` 有变化时刷新这三项（消息读自已装目录；`precheck` 删则清空，被改成 shell job 也刷回包内消息），**不动** `schedule`/`max_runs`/`expires_at`（改时机用 `yomi cron update`）。`ext:<名>:` 归扩展。
7. 注册表：包外 `<data_dir>/extensions/ext.lock`（唯一注册表，无 sqlite 表）原子重写 `[[extensions]]`，记 source/rev、blake3 hash、资源清单、安装时间；不改包内 `ext.toml`，包内同名 `ext.lock` 仅作普通文件不解析。安装/卸载共用进程级锁串行。
8. MCP 热更（`mcp` feature 下）：install/remove 成功返回后自动重扫 `extensions/*/mcp.toml` 并 diff 应用（规则见 `yomi doc mcp`）。热更最长等锁 240 秒，超时未完成仅记告警、不回滚安装结果，命令仍成功退出，报告含可选 `mcp_reload_warning` 且 CLI 在 stderr 打印 `Warning:`，按提示执行 `yomi mcp reload` 即可收敛；install 在换目录后于挂载/init/cron 阶段失败则不触发本步，重跑 `install` 或 `yomi mcp reload` 收敛。未变 server 不断连（stdio PID 不变），被删/改名的 server 与 remove 的包关闭连接并回收进程。

复制完先写 provisional 条目（资源沿用旧记录、首装为空表），此后失败留下的目录/部分挂载/条目靠重跑 install 原位收敛（报错也会提示重跑 `install`）。

## remove 语义

`<名>` 须过扩展名校验且 cron 存储已配置（否则报错不动资源）。按序执行四步——**遇硬 IO/cron 错误立即中止、CLI 非零报错（已删部分不回滚、lock 保持原样），修好重跑 remove 收敛**；步骤 2/3 的「无权处理」只记 warn 列入留下清单并继续：

1. 按 `ext:<名>:` 前缀删 cron——用户手改过 `schedule` 的 job 也删不恢复（想保留先记录）。
2. 摘 hooks/bin symlink：候选 = lock 清单 ∪ 包目录扫描；仅当槽位是 symlink 且链接目标文本精确等于本包拼接路径才摘，目标被换或非 symlink 留 warn 并记入留下清单。
3. 删 `extensions/<名>`：symlink 只删链接；实体目录须 `ext.toml` 可解析且其 `name` 在 `ext.lock` 有条目才删，否则留 warn 保留。
4. 仅当包目录实删成功才删 `ext.lock` 对应条目并写盘（lock 损坏按空表读、不写回；写盘失败仅记 warn）。

`ext.lock` 丢失仍回滚 cron 与挂载，实体包目录因无归属证明保留。CLI 退出码 0 时：四项全无变动（含无留下挂载）打印 `Extension <名> is not installed (nothing to remove)`；否则首行 `Removed extension <名>`，包目录未删则带 `(partial: see left items)`，逐行列 `cron <名> deleted`、`<路径> unlinked`、`<路径> left in place (slot content changed)`。

## health 与 snippet

| health | 含义与处置 |
|---|---|
| `ok` | 有条目且 hash 与目录一致 |
| `modified` | 有条目但 hash 不符（手改过）；直接重跑 `install <来源>` 刷新即可，不必先 remove（避免清掉自定义 cron schedule） |
| `foreign` | 目录在但无 lock 条目（手放/manifest 损坏/残留）；确认无用后删目录或换名 |
| `unreadable` | 有条目但读文件失败致 hash 计算失败（非超限）；修权限后重跑 install 或 remove + install |
| `oversized` | 有条目但单文件 >1 MiB、总 >256MB 或 >1 万文件，超出上限致 hash 拒绝计算；移走大文件（源仓超限先修源）后重跑 install |

snippet 规则：

- 扫描与上限：扫 `extensions/*/snippets/*.md`（只读常规文件，不可读源跳过）；**跳过 `.` 开头的扩展目录与文件名，单扩展按文件名序最多取前 64 个（超出忽略）**。
- 拼装：按「扩展名字典序 → 文件名序」拼进 system prompt（项目 memory 后、skills 前），每段各带标题 `# Extension: <名>`；单文件 16KB 截断带标记，无 snippet 不注入。
- 缓存：60s 进程级缓存跨会话共享（install/remove 不清缓存）：TTL 内新会话仍拿旧缓存，改动最晚约 1 分钟在新 spawn 会话生效。
- 验证：跑 `yomi rpc preview_system_prompt`（可传 `'{"working_dir":"…"}'`，同走上述缓存）后 grep `Extension: <名>`。

## 边界与排障

- v1 不挂载 `tools/`（外挂 tool 见 `yomi doc tools`）与 `skills/` 目录；MCP 工具走包内 `mcp.toml`，见上文。扩展 hook 与用户 hook 同点按条目名字典序混排（约定 `50-` 起名）。
- 信任边界 = 能写 `<data_dir>` 者 + 源仓写者：脚本以 daemon 权限运行，`bin/` 因 PATH 前置可遮蔽系统同名命令；重装 GitHub 源（锁分支/tag 时）会拉入源仓新 commit。

| 现象 | 原因与处置 |
|---|---|
| `mount conflict: ...`（含 `hooks/`、`bin/` 路径） | hook/bin 挂载位被占；挪走冲突项重跑 install |
| `mount conflict: extensions slot ... is occupied...` | `extensions/<名>` 无 `ext.lock` 同名条目；确认无用后删该目录（或换名）再重装 |
| `invalid package: ...` | manifest 或 `mcp.toml` 预校验失败；按 `yomi doc ext-pkg` 与报错改 |
| `fetch failed` / `git clone failed` | 仓/ref/子目录/权限/网络问题或 clone 超时/超限；核对来源 |
| `init: ...` | 超时或非零退出（126 多为缺执行位）；修好重跑 install（见 `yomi doc ext-pkg init`） |
| `ext.lock corrupt` | lock 损坏：install 拒写不动槽位，list/remove 按空表读（health 显 `foreign`，remove 不删实体目录）；手修或备份删除 lock 后重装 |
| cron `exists, identical` | 已存在且一致未改（正常提示） |
| bin 命令 not found | 无执行位或条目未挂；对已装文件 `chmod +x` 后新子进程生效 |
| remove 留下槽位或目录 | symlink 目标被换或无归属证明（保护性保留）；核查后手动删 |
