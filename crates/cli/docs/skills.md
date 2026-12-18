# skills

相关：`yomi doc extensions`（扩展点总览）。

## 目录与生效

skill = 目录 + `SKILL.md`：frontmatter 写用途，正文写操作约定。system prompt 只放索引（name + description + path），命中 description 时 agent 用 `read` 读正文。

默认三层目录按表中从上到下优先级由低到高（同名时高优先级层胜出，即 **工作区 > 数据目录 > 全局**；`config.toml` 的 `skill_folders` 会替换前两层路径）：

| 层 | 路径 | 适用 |
|---|---|---|
| 全局 | `~/.agents/skills` | 跨工具共享（其他 agent 工具也读） |
| 数据目录 | `<data_dir>/skills`（默认 `~/.yomi/skills`） | yomi 专有 |
| 工作区 | `<工作目录>/.agents/skills` | 项目专用；会话工作目录取 `working_dir`（缺省 `<data_dir>/workspace`），不存在不扫描 |

- 安装 = 把目录放进任一 skill 根目录（无专用安装 CLI）；跟随 symlink（同一真实目录去重防环），跳过 dangling 链接与不可读项（记 warn 不中断）。
- daemon 扫描缓存 60s、跨会话共享：改动最晚约 1 分钟进新 spawn 会话索引，已运行会话索引不变（无 reload）。`yomi skill list` 实时扫盘不走 daemon 缓存，按 CLI 当前目录叠加工作区层列清单，并提示被手动排除的数量。
- 社区安装命令 `npx skills add <owner/repo> -g -y -s <skill名> -a '*'`（直接裸跑是交互式的；`-g` 全局、`-y` 免确认、`-s` 指定 skill）：`-a '*'` 装到全部 agent 的全局目录（含 `~/.agents/skills`；个别 agent 不支持全局安装导致部分失败时不影响其他目录）；`-l` 只列出仓库内 skill 不安装。锁文件 `~/.agents/.skill-lock.json` 由该工具自维护，yomi 不读不写（在扫描目录外）。

## SKILL.md 格式

```markdown
---
description: 一句话写清什么时候该用这个 skill（触发词放这里）
---

正文：操作步骤、约定、注意事项。
```

- frontmatter 必填（首行与闭合行都是 `---`），缺失、未闭合或 YAML 解析失败跳过；`description` 默认空串（索引无触发词，模型不主动命中）；可选 `disable-model-invocation: true` 不进索引只能按路径 `read`（合并后过滤，高层同名项设 `true` 会连低层同名项一起屏蔽）。第三方 `name`/`metadata`/`allowed-tools` 忽略不报错。
- name 按路径推导（不读 frontmatter `name`）：父目录相对各层根的各级目录名以 `:` 连接，`<根>/foo/SKILL.md` → `foo`、`<根>/suite/child/SKILL.md` → `suite:child`。
- 默认只索引第一级（`foo/SKILL.md`），更深嵌套不进索引、由父级 `SKILL.md` 正文指引 agent 按需读取子文件。`config.toml` 设 `skill_scan_depth = 2`（或 env `YOMI_SKILL_SCAN_DEPTH`，设 `0` 钳回 `1`）可按 `<根>/分组/foo/SKILL.md` → `分组:foo` 平铺索引：须 `yomi daemon restart`（reload 不行），且同套件子项会一并进索引。
- 伴生脚本、reference、模板放 skill 目录内，正文用相对路径引用。
