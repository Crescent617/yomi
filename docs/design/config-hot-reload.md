# 配置热更新（config hot-reload）

`yomi config reload` 让运行中的 daemon 从磁盘热更配置，不整机重启。P0 范围：
channel 配置真正热生效 + 配置快照基础设施；其余段只更新快照，如实上报
`pending_restart`。

## 1. 入口与范围

- 入口：wire `Reload` → `Kernel::reload_config`（`yomi config reload` 与 GUI
  「重新加载配置」共用）。
- 真正即时生效的只有 `[[channels]]` 段；`agent` / `tasks` / `models` / `gc` /
  `features` / `auto_approve` / `max_checkpoints` 在 P0 只换快照——消费方仍读
  启动副本，响应里列入 `pending_restart`，下次重启完全生效。

## 2. 架构：ConfigStore 与 prepare→commit

`ConfigStore` 持有：生效配置快照、配置路径（单点事实源，`store.path()`）、
reload 互斥锁、上一份生效的原始文件内容（`last_good`，磁盘回滚源）。

一次 reload 的生命周期：

1. **prepare**：读盘 → `parse_effective_config`（含 env overrides + finalize +
   validate）→ `diff_configs`。只产出计划，不生效。配置文件缺失直接报错、
   保持现状（按默认收敛会停掉全部 channel，误删文件不能造成这种破坏）。
2. **分发应用**：channels 变化走 `ChannelHub::reconcile` 实例级收敛（见 §5），
   有总时长上限（180s）；C 类字段先回退为生效值（见 §3）。
3. **commit**：全部成功才替换快照、记 `last_good`；任一步失败不 commit。

`set_config_guarded`（wire `SetConfig`、`/bind` 的写盘）与 reload 共用同一把
锁：写盘要么先于 prepare 被本次读到，要么后于 commit 留给下次，不会被静默
架空。边界：CLI `yomi config set` 直接写文件、不经此锁。

## 3. 分类规则

`diff_configs` 对两个生效配置做穷尽解构（新增 `Config` 字段会编译失败，
强制当场归类），分四类：

| 类 | 字段 | reload 行为 |
| --- | --- | --- |
| A | `[[channels]]` 内的 gate 参数（`require_mention`、`allowed_*`/`blocked_*`、`chat_users` 等） | 就地替换实例配置，连接不断 |
| B | `[[channels]]` 的增删、启停、凭据（platform 段） | 实例级 reconcile：蓝绿重建，先探活再切换（§5） |
| C | `data_dir`、`log_dir`、`socket_auth_hash`、`[env]`、`skill_folders`、`skill_scan_depth` | **不拒绝**：这些字段回退为当前生效值，其余改动照常应用；磁盘保留用户完整意图（重启后生效），响应 `restart_required` 点名 |
| 其余 | `agent`、`tasks`、`models`、`gc`、`features`、`auto_approve`、`max_checkpoints` | 快照替换，响应列 `pending_restart`，下次重启完全生效 |

`[env]` 归 C 是硬约束而非保守：`inject_env` 走 `std::env::set_var`，删掉的项
在进程内无法回滚。

## 4. 失败与回滚语义

- **应用失败**（reconcile 报错或超时）：内存快照保持旧值（不 commit）；
  channel 实例状态向旧配置回滚；磁盘写回 `last_good`——覆盖前把盘上当前
  内容（被拒版本，可能含用户草稿或 bind 刚落的凭据）备份为
  `config.toml.rejected-<时间>.bak`，备份路径写进错误消息。
- **盘上内容读不出**（如被存成非 UTF-8）：拒绝覆盖磁盘——无法备份就抹掉
  用户编辑与「覆盖前备份」的承诺相反，错误消息如实说明。
- **回滚本身失败**：错误消息区分「应用失败」与「实例/磁盘回滚失败」，
  不谎称已回滚。
- **回退后无实际变化**：短路返回 `changed: false`，`restart_required` 仍
  如实上报（盘上的 C 类意图在重启前每次 reload 都会提醒）。

## 5. 蓝绿重建与探活

channel 凭据/平台变化走蓝绿：起新实例 receiver → `await_ready` 探活 →
成功才停旧实例接入新实例；探活失败丢弃新实例、保留旧连接，整次 reload
按应用失败走 §4 回滚。

- 探活必须是真的：飞书看 ws 握手结果（限流/网络类瞬时失败不当凭据错），
  telegram 用一次 `getMe` 分辨坏 token（`getUpdates` 的 401 在接收循环里
  只打 debug 重试、永不上浮）。默认实现「立即就绪」= 盲切，生产适配器
  必须显式覆盖。
- 接班 receiver 置 `resume_pending`：从服务端确认位点续传——旧实例刚停，
  未确认的更新是重建窗口的在途消息；冷启动才 `skip_backlog` 丢弃历史包袱。
- 停旧实例先 cancel 后摘除：等退出的窗口内 in-flight 回复照常路由；
  摘除后紧随的同名启动不会拉出双实例并发（telegram 同 token 双 poller
  409、飞书重推重复消息）。
