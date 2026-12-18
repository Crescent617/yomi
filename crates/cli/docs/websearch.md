# web_search 工具

相关：`yomi doc config`（`[env]` 注入与 restart 规则）。

## 引擎与配置

内建 `web_search`（feature `websearch` 默认开；同名外挂工具按其自声明 `level` 判权限，不强制 `Safe`）。前四引擎设非空 env 启用，按优先级串行 fallback（DuckDuckGo/Bing 无需 env 恒在兜底）：

| 优先级 | 引擎 | env | 备注 |
|---|---|---|---|
| 1 | SearXNG | `SEARXNG_URL` | 自托管，推荐 |
| 2 | Kimi | `KIMI_AGENT_API_KEY` | 可选 `KIMI_SEARCH_ENDPOINT` 换端点 |
| 3 | Serper | `SERPER_API_KEY` | 付费 Google Search API |
| 4 | Brave | `BRAVE_API_KEY` | 付费 Brave Search API |
| 5 | DuckDuckGo | — | 免费 HTML 抓取兜底 |
| 6 | Bing | — | 免费 HTML 抓取兜底 |

首个非空结果集胜出；报错（含 429）或空结果落到下一引擎，无内建限流或 429 重试。因引擎数恒 ≥2，全失败恒报 `All sources failed: …` 拼接各引擎原因（首要诊断）。

- 参数：`query` 必填非空且 ≤1000 字节（按字节非字符）；`num_results` 默认 5（schema 标 1–10 但无 `maximum` 也不截断；Brave/Kimi 请求参数 `count`/`limit` 截到 20，结果解析仍按原 `num_results` 截，故二者实际返回通常至多 20 条）；`fetch_content` 默认 `true`。
- 配置：`yomi config set env.SEARXNG_URL http://127.0.0.1:8080` 写 `[env]`（覆盖宿主变量），增删改须 `yomi daemon restart`（reload 不行）。GUI 启动读 `~/.env`（Windows `%USERPROFILE%\.env`，不覆盖已有进程变量）后注入 `[env]`，改 `~/.env` 须重启 GUI。

## 注意事项

- SearXNG JSON 格式：yomi 请求 `format=json`，SearXNG 默认只开 HTML——`settings.yml` 加 `formats: [html, json]` 并重启容器，否则 SearXNG 失败落到下一引擎。
- `fetch_content=true`：自带非空白正文全附（仅 Kimi 服务端爬取提供正文，其余引擎只有摘要 snippet），另对无正文结果按序最多补抓 3 条网页（每页 15s 总超时，失败略过该条不换引擎）。自带与补抓正文每条均 ≤2000 字节（含截断后缀）且最多 30 行（超行补 `[...]`）。结果带 `Source: <引擎名>` 标明命中引擎。
- 抓完整网页用 shell `curl` 落盘（`web_fetch` 已移除）。冒烟：`yomi run --yolo "用 web_search 查 <词>，报告结果来源引擎"`。
