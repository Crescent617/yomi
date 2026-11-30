# 渠道管理：多绑、卸载、真实状态与错误明细（/channels）

状态：已实现
作者：FlashSoft
关联：`crates/kernel/src/channels/bind.rs`、`crates/kernel/src/channels/hub/mod.rs`、
`crates/tui/src/components/channel_manager_dialog.rs`、`crates/tui/src/components/bind_dialog.rs`

## 1. 背景与问题

原 `/bind feishu`（e35b003d 引入）存在四个问题：

1. **无法绑定第二个飞书渠道**：通道名写死 `feishu-bot`，`upsert_channel`
   同名原位替换，第二次绑定必然覆盖第一个。
2. **无法删除渠道**：只有 upsert 没有 remove，只能手编 `config.toml` 再重启。
3. **授权链接缺少官方 SDK 参数**：裸 `user_code` 链接在浏览器打开后走不完
   PersonalAgent 创建回调，`poll` 一直 `authorization_pending`。
4. **运行状态假在线**：飞书适配器内部无限重试且不返回 `Err`，hub 状态永远停在
   `Connecting`，凭据错误也显示在线，且 `ws endpoint error` 缺少错误码。

## 2. 目标 / 非目标

**目标**

- 一个飞书账号下可绑定多个机器人（多个 `[[channels]]` 块）。
- `/channels` 内完成全生命周期：查看状态、新增、删除、换绑（re-bind）、查看明细与报错。
- 状态真实反映传输层连接（`online` / `connecting` / `error` / `offline` / `disabled`）。
- wire 纯增量，不升协议版本。

**非目标**

- 不动飞书会话内的 `/bind [session_id]`（会话路由命令，另一命名空间）与 CLI
  `yomi channel new-thread`（渠道动作命令，另一语义）。
- 不在 GUI 提供绑定/渠道管理入口（GUI 原有 `/bind` 浮卡已移除；wire 与 `KernelApi`
  能力保留，未来如需 GUI 面板可直接复用）。
- 不支持飞书以外平台的设备授权绑定（`BindPlatform` 仍只有 `Feishu`）。

## 3. 命令与命名

- TUI 命令：**`/channels`**（复数，对齐 TUI `/sessions`、`/models`、`/todos`
  管理语义；TUI 不再提供 `/bind`）。
- 热键：`j/k` 移动、`a` 新增、`d` 删除、`r` 换绑、`Enter`/`e` 明细、`Esc` 关闭/返回。

## 4. TUI 交互

### 4.1 列表面板（ChannelManagerDialog）

```
╭ Manage Channels ─────────────────────────────────╮
│  ❯ feishu-work          feishu      online       │
│    feishu-mine          feishu      error        │
│    old-bot              feishu      disabled     │
│                                                  │
│  [a]dd  [d]elete  [r]e-bind  [e] details  [Esc] close │
╰──────────────────────────────────────────────────╯
```

- 列：`name` · `platform` · `status`。
- 状态颜色（`theme.rs` 语义色）：`online`=accent_success、`connecting`=accent_warning、
  `error`=accent_error、`offline`/`stopped`/`disabled`=text_muted。
- 打开期间每 3s（30 个 100ms Tick）触发一次 `ChannelManagerRefresh`，经 `DIALOG_SHOW`
  原地合并：保留选中行与面板模式；命名输入（Naming）与删除在途（Busy）期间暂停刷新。
- 新增（`a`）：内联命名行，预填建议名（`feishu-bot-2`…），回车接受或编辑后确认，
  关闭面板并发出 `CommandBind { name, force: false }`。
- 删除（`d`）：行内 `Delete <name>? [y/n]` + 说明；`y` 进入 Busy → 删除成功关面板、
  弹 notification 并等待 daemon 重启断连；失败回列表错误行并解锁。
- 换绑（`r`）：行内 `Re-bind <name>? [y/n]`；`y` 发出
  `CommandBind { name: Some(name), force: true }`。

### 4.2 明细视图（Enter / e）

```
╭ Channel: feishu-work ────────────────────────────╮
│  status:    error                                │
│  platform:  feishu                               │
│  app_id:    cli_ab839071fb781d0b                 │
│  enabled:   true                                 │
│  admins:    ou_a492e1850b8dd975a089439f...       │
│                                                  │
│  Last error:                                     │
│  Platform API error: ws endpoint error (code     │
│  99991661): unknown                              │
│                                                  │
│  [Esc] back   [r]e-bind   [d]elete             │
╰──────────────────────────────────────────────────╯
```

- 展示 config 明细（platform/app_id/enabled/admins）+ 运行时状态 + 完整 `last_error`
  （自动折行）；无错误时按状态给出提示（`offline` 提示启动/重启 daemon）。
- `e`/`Enter`/`Esc` 返回列表；明细内可直接按 `r` 换绑、`d` 删除。

### 4.3 授权弹窗（BindDialog）

- 显示 `will be saved as: <channel_name>`。
- 授权链接按内宽折行展示，`c` 复制链接（`Msg::CopyText` → arboard → notification）。
- 从 `/channels` 进入（`BindFlow.return_to_channels = true`）：`Esc` 关闭弹窗后
  返回 `/channels` 面板并刷新列表，而不是直接退回聊天输入框。
- 不内嵌终端二维码（飞书 App 扫一扫已拦截端内注册链接，桌面浏览器打开即可授权）。

## 5. kernel 变更

### 5.1 通道名解析与删除（bind.rs）

- `resolve_channel_name`：显式 name 校验 `^[a-z0-9][a-z0-9-]{0,31}$`，重名需 `force`；
  缺省按现有全部块（含 disabled）自动编号 `feishu-bot`、`-2`…（填 gap）。
  结果固化在 `BindSession.channel_name`。
- `with_sdk_source_params`：为 `verification_uri_complete` 追加缺失的
  `from=sdk&tp=sdk&source=yomi`。
- `poll_pending_hint`：非标准 pending 响应提取 `error_description`/`msg`/`code` 透传；
  `slow_down` 按 +5s 退避。
- `remove_channel`：文本级移除 `[[channels]]` 块（含 `[channels.*]` 子表，吸收块前
  分隔空行），写前留 `.bind-bak`；`ChannelListConfig` 用 `toml` 解析，绝不返回 secret。
- `cancel_by_channel_name`：`ChannelRemove` 前取消同名在途会话，防止删除后被写回。
- `channel_mappings` 不随删除清除：同名重绑自动恢复会话归属。

### 5.2 真实运行状态（channels/mod.rs + hub/mod.rs）

- `ChannelStatus` 增加 `Online`；`ChannelInfo` 增加
  `#[serde(default, skip_serializing_if = "Option::is_none")] last_error: Option<String>`。
- 新增 `ChannelRuntimeState { status, last_error }`，`ChannelInstance` 持有
  `tokio::sync::watch::Receiver<ChannelRuntimeState>`（替代原 `AtomicU8`）。
- `PlatformAdapter` 新增带默认实现的 `run_receiver_with_status(incoming, cancel, state_tx)`：
  默认委托 `run_receiver`（14 处测试 mock 零改动），终态仍由 hub 统一写入。
- `FeishuAdapter` / `TelegramAdapter`：连接成功上报 `Online`（清空错误），内部重试
  失败上报 `Error` + 错误详情；飞书断连重连时上报 `Connecting`。
- `ws_endpoint()` 错误携带平台错误码：`ws endpoint error (code <code>): <msg>`。

### 5.3 wire（纯增量，不升版）

```rust
ChannelBindBegin { platform: String, domain: Option<String>,
                   #[serde(default)] name: Option<String>,
                   #[serde(default)] force: bool }
BindBegin        { ..., #[serde(default)] channel_name: String }
ChannelListConfig                                  // → Vec<ChannelConfigEntry>
ChannelRemove { name: String }                     // → ()；删除 + 重启
// ChannelInfo { name, status, #[serde(default)] last_error } + status "online"
```

## 6. 验证

- `bind_test.rs`：命名解析（自动编号/gap/disabled/非法/重名/force）、文本删除、
  config 列表（secret 不外泄）、SDK 参数拼接、pending hint、在途取消。
- `dispatcher_test.rs`：`ChannelListConfig` / `ChannelRemove` wire 往返、未知 name
  不重启、备份与重启触发。
- `feishu_test.rs`：`ws_endpoint` 错误码透传与 `run_receiver_with_status` 错误上报。
- `channel_manager_dialog_test.rs`：按键重绘、状态机流转、明细打开/返回、
  原地刷新保留选中与模式、Tick 节流。
