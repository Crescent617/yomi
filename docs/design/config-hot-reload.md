# 配置热更新（config hot-reload）

`yomi daemon reload` 让运行中的 daemon 从磁盘重读配置，不整机重启；差异查询是
`yomi daemon config`。字段两分的规则与用户视角见 [`docs/CONFIG.md`](../CONFIG.md)
「修改后如何生效」——本文只写实现侧的切法与不变量。

## 三条契约

1. **盘是意图**。配置文件是用户的文档。daemon 的任何失败路径都不写它：不校验
   回写、不回滚、不备份、不落 `.bak`。失败记进 `ConfigStore` 的 `last_error`
   （仅配置锁排队超时不记，避免把「忙」记成配置错误），由 `yomi daemon config` 展示。
2. **内存是已生效**。`ConfigStore` 持有最近一次成功应用后派生出的 `Snapshot`。
   工作单元（一次 agent run、一条频道消息、一轮 GC、一次模型解析）在开始时取一次
   快照，生命周期内不变——所以热更的语义是「下一个工作单元生效」，不是「正在跑的
   东西中途换参数」。
3. **只有两类字段，且分类不靠登记表**。值类=能重新派生的全部字段，换快照即生效；
   资源类=进程内已构建、换不掉的东西（数据库句柄、日志订阅、监听端口与 auth、
   进程环境、技能扫描器）。`diff()` 对 `Config` 做穷尽解构，新增字段会编译失败、
   强制当场归类；默认进值类，只有真的是资源才落 `restart_only`。

## 一次 reload 的生命周期

（`mcp` feature 下同时热更插件 MCP；MCP 侧契约细则见 `docs/MCP.md`。）

1. 取 `config.toml` reload 锁（上限 30s；`/channel connect` 落凭据、wire `SetConfig`
   写盘共用这把锁，写盘与「读盘算 diff + 换快照」不会交错）。
2. 锁内读盘解析并校验（env overrides + finalize + validate，含资源类与通道约束）。
   文件缺失直接报错保持现状：按默认配置收敛会停掉全部 channel。
3. `mcp` feature 下取 MCP `reload_lock`（上限 30s）并锁内扫描插件 `mcp.toml` 合并快照：
   与内存无差异则立即放 MCP 锁，有差异持锁往下走。MCP 等锁超时整次拒绝；
   包级/单台错误不阻塞，随快照 diff 隔离。
4. `config.toml` 与 MCP 都无差异 → 清旧 `last_error` 并返回 `{changed:false}` 短路，
   不改写磁盘文件与运行配置快照。
5. `derive()` 派生新 `config.toml` 快照（`system_prompt` 保留模板原文、spawn 时渲染，feature 拍平、模型表建表）。
6. `[[channels]]` 有差异 → `ChannelHub::reconcile` 实例级收敛（见下），
   失败则以旧配置再收敛一次还原实例，仍报错、仍不 commit（回滚也失败提示重启）。
7. `commit()` 换 `config.toml` 快照（如有变化）并应用 MCP 快照。响应 `{changed, applied}`。

## 为什么消费方必须现读快照

启动时把配置摊成多份副本（`Kernel.agent_config` / `AgentShared.models` /
`Conductor.base_prompt` …）曾是热更的根：快照换了，副本还是旧的，于是只能
如实上报「这些段等重启」——那就不是热更，是一个读不到的即时状态。现在配置只有
一个主人 `ConfigStore`，`Kernel` / `Conductor` / `AgentShared` 都经它现读：

| 读者 | 读什么 |
| --- | --- |
| `Kernel` | `config_store()`：状态报告、`file` 意图侧、默认模型名 |
| `Conductor` | 每次组装 agent（system prompt、工具开关、blocklist、max_iterations） |
| `AgentShared` | 模型表、默认模型、审批级别（`models_map` / `default_model_name` / `auto_approve_level`） |

## 蓝绿重建与探活

channel 凭据/平台变化才重建（唯一断 ws 的分支）：起新实例 receiver →
`await_ready` 探活 → 成功才停旧实例（cancel 后等三环退出，5s 兜底）→ 切换。

- 探活必须是真的：飞书看 ws 握手结果（限流/网络类瞬时失败不当凭据错），
  telegram 用一次 `getMe` 分辨坏 token（`getUpdates` 的 401 在接收循环里只打
  debug 重试、永不上浮）。`PlatformAdapter::await_ready` 刻意没有默认实现——
  默认「立即就绪」等于盲切，凭据改错会杀掉好连接换一个永远连不上的。
- 接班 receiver 置 `resume_pending`：从服务端确认位点续传——旧实例刚停，未确认的
  更新是重建窗口的在途消息；冷启动才丢弃历史包袱。
- 停旧实例先 cancel 后摘除：等退出的窗口内 in-flight 回复照常路由；摘除后紧随的
  同名启动不会拉出双实例并发（telegram 同 token 双 poller 409、飞书重推重复消息）。

## 超时预算

单次收敛 60s 上限（单 channel 最坏 10s 探活 + 5s 停等），apply 与失败回滚各算一次；
MCP 热更服务端最坏预算约 143s（等锁 30 + 关闭约 23 + 预连批 90）。客户端 RPC 预算 360s
（`RELOAD_CLIENT_TIMEOUT`），用编译期断言钉住「客户端 > 配置锁 30s + 两轮收敛 120s
+ MCP 热更最坏预算（`mcp` feature 开启时）」——两者写散会让 client 先报失败、daemon 还在锁里落定。

## 代码位置

| 主题 | 位置 |
| --- | --- |
| 快照、diff、分类、`daemon config` 的数据源 | `crates/kernel/src/config/effective.rs` |
| reload 编排与超时预算 | `crates/kernel/src/kernel/reload.rs` |
| 实例生命周期（起/探活/转正/停/重建） | `crates/kernel/src/channels/hub/instance.rs` |
| 实例对账 | `crates/kernel/src/channels/hub/reconcile.rs` |
| wire 入口 | `ReqMethod::Reload`、`ReqMethod::ConfigStatus` |
| CLI | `yomi daemon reload`、`yomi daemon config` |
