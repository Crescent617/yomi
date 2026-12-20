//! channel 实例的生命周期：起 receiver → 就绪探活 → 接入 gate/dispatch
//! 三环 → 停（等三环退出）→ 蓝绿重建。`ChannelHub` 持有实例表与对外接口，
//! 实例怎么起怎么停都在这里。

use super::{
    advance_history_cursor, command_reply_anchor, gate_message, handle_incoming_message,
    parse_channel_command, record_passive_receipt, resolve_reply_in_thread, send_command_reply,
    send_gate_reaction, ChannelCommand, ChannelEvent, ChannelHub, Gate, REBUILD_PROBE_TIMEOUT,
    STATUS_CONNECTING, STATUS_ERROR, STATUS_IDLE, STOP_AWAIT_TIMEOUT,
};
use crate::channels::dedup::should_skip_duplicate;
use crate::channels::{ChannelConfig, PlatformAdapter};
use crate::kernel::Kernel;
use crate::types::Result;
use dashmap::DashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// 已拉起 receiver、尚未接入消息处理（gate/dispatch）的实例——
/// 蓝绿重建的「绿」侧与常规启动的公共前半段产物。探活成功由
/// [`ChannelHub::activate_instance`] 转正；失败直接 cancel，缓冲在
/// incoming 队列里的事件随实例一并丢弃。
struct PreparedInstance {
    instance: ChannelInstance,
    incoming_rx: mpsc::Receiver<ChannelEvent>,
    recv_handle: tokio::task::JoinHandle<()>,
    kernel: std::sync::Weak<Kernel>,
    /// 探活期间的取消兜底：`PreparedInstance` 被就地丢弃（reload 的总时长
    /// 上限到了、future 被 drop，正常路径走不到 `discard_prepared`）时也要
    /// 把 receiver 停掉——否则它带着平台连接活下来、没登记进实例表，回滚再
    /// 起同名频道就成了同一 token 双 poller。
    cancel_on_drop: CancelOnDrop,
    /// 同名实例共享的判重表：随 `PreparedInstance` 持强引用跨过蓝停绿起的
    /// 切换窗口，避免蓝三环退出后表被回收、绿激活时拿到新空表而重处理蓝已处理的消息。
    event_dedup: Arc<crate::channels::dedup::EventDedup>,
}

/// 只做一件事：被丢弃时取消它守着的 token（`disarm` 之后不再取消）。
struct CancelOnDrop(Option<CancellationToken>);

impl CancelOnDrop {
    fn new(token: CancellationToken) -> Self {
        Self(Some(token))
    }

    /// 实例转正时交出所有权：这个 token 是实例的取消令牌，不能跟着守卫一起丢。
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = self.0.take() {
            token.cancel();
        }
    }
}

/// A running channel instance.
pub(crate) struct ChannelInstance {
    /// 实例当前配置：`Arc` 共享——每消息的 gate/dispatch 只撞引用计数，
    /// 不克隆整份配置；reconcile 换配置时换的是这个 `Arc`。
    pub(crate) config: Arc<ChannelConfig>,
    pub(super) status: Arc<AtomicU8>,
    pub(crate) adapter: Arc<dyn PlatformAdapter>,
    /// 单实例取消令牌（intake 的子 token）：reconcile 停/重建实例用，
    /// 不影响其他实例与全局 intake。
    cancel: CancellationToken,
    /// 接收三环的收尾句柄（watcher：recv→gate→dispatch 全部退出后
    /// 完成）：`stop_instance` 据此 await 终止，杜绝同名双实例并发
    /// 窗口（旧 receiver 未退尽，新实例已拉起——telegram 同 token
    /// 双 poller 409、飞书重推重复消息）。
    done: Option<tokio::task::JoinHandle<()>>,
}

impl ChannelInstance {
    /// 测试用构造（`status` 字段刻意保持私有，测试走这里）。
    #[cfg(test)]
    pub(crate) fn test_instance(config: ChannelConfig, adapter: Arc<dyn PlatformAdapter>) -> Self {
        Self {
            config: Arc::new(config),
            status: Arc::new(AtomicU8::new(STATUS_IDLE)),
            adapter,
            cancel: CancellationToken::new(),
            done: None,
        }
    }

    /// 测试用构造（带外部持有的 cancel，供 reconcile 停实例测试断言取消行为）。
    #[cfg(test)]
    pub(crate) fn test_instance_with_cancel(
        config: ChannelConfig,
        adapter: Arc<dyn PlatformAdapter>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            config: Arc::new(config),
            status: Arc::new(AtomicU8::new(STATUS_IDLE)),
            adapter,
            cancel,
            done: None,
        }
    }
}

/// 热更视图：每消息从实例表取当前配置——reload 的 reconcile 换的是实例里
/// 那个 `Arc`（gate 参数热更，ws 不断连）；实例缺席（停止中）退回启动快照。
/// 取到的是 `Arc`，所以每条消息只撞引用计数，不克隆整份配置。
#[derive(Clone)]
pub(crate) struct LiveChannelConfig {
    pub(crate) instances: Arc<DashMap<String, ChannelInstance>>,
    pub(crate) name: String,
    pub(crate) startup: Arc<ChannelConfig>,
}

impl LiveChannelConfig {
    pub(crate) fn get(&self) -> Arc<ChannelConfig> {
        self.instances.get(&self.name).map_or_else(
            || Arc::clone(&self.startup),
            |instance| Arc::clone(&instance.config),
        )
    }
}

impl ChannelHub {
    pub(super) async fn start_instance(
        &self,
        config: ChannelConfig,
        token: CancellationToken,
        kernel: std::sync::Weak<Kernel>,
    ) -> Result<()> {
        let prepared = self.prepare_instance(config, token, kernel, false).await?;
        self.activate_instance(prepared);
        Ok(())
    }

    /// 拉起实例的 receiver（平台 ws 连接）但不接入消息处理——常规
    /// 启动与蓝绿重建探活（[`Self::rebuild_instance`]）共用的前半段。
    /// 探活窗口内到达的事件缓冲在 incoming 队列（cap 256）。
    ///
    /// `resume_pending`：蓝绿重建置 true——接班 receiver 从服务端确认
    /// 位点续传在途消息；冷启动置 false（skip 历史包袱）。
    async fn prepare_instance(
        &self,
        config: ChannelConfig,
        token: CancellationToken,
        kernel: std::sync::Weak<Kernel>,
        resume_pending: bool,
    ) -> Result<PreparedInstance> {
        let name = config.name.clone();
        info!(channel = %name, "starting channel");
        for event in &config.disabled_events {
            if !config
                .platform
                .known_event_names()
                .contains(&event.as_str())
            {
                warn!(
                    channel = %name,
                    event = %event,
                    "disabled_events entry not recognized for this platform"
                );
            }
        }

        let adapter = self.make_adapter(&config.platform, resume_pending)?;
        adapter.set_raw_subscriber_count(self.raw_event_subscribers());
        let status = Arc::new(AtomicU8::new(STATUS_CONNECTING));

        let (incoming_tx, incoming_rx) = mpsc::channel::<ChannelEvent>(256);
        let sub_cancel = token.child_token();

        let adapter_clone = Arc::clone(&adapter);
        let cancel_clone = sub_cancel.clone();
        let name_recv = name.clone();

        // Spawn the adapter receiver
        let status_recv = Arc::clone(&status);
        let recv_handle = tokio::spawn(async move {
            match adapter_clone.run_receiver(incoming_tx, cancel_clone).await {
                Ok(()) => {
                    info!(channel = %name_recv, "receiver exited cleanly");
                    status_recv.store(STATUS_IDLE, Ordering::Relaxed);
                }
                Err(e) => {
                    error!(channel = %name_recv, error = %e, "receiver error");
                    status_recv.store(STATUS_ERROR, Ordering::Relaxed);
                }
            }
        });

        Ok(PreparedInstance {
            instance: ChannelInstance {
                config: Arc::new(config),
                status,
                adapter,
                cancel: token.clone(),
                done: None,
            },
            incoming_rx,
            recv_handle,
            kernel,
            cancel_on_drop: CancelOnDrop::new(token),
            event_dedup: self.shared_event_dedup(&name),
        })
    }

    /// 实例转正：spawn gate/dispatch 三环并登记实例表。蓝绿探活期间
    /// 缓冲在 incoming 队列里的事件由 gate 按序接管（不丢不重）；
    /// 全程用正式名——store 映射、路由、历史游标不会落临时名。
    fn activate_instance(&self, prepared: PreparedInstance) {
        let PreparedInstance {
            mut instance,
            incoming_rx,
            recv_handle,
            kernel,
            cancel_on_drop,
            event_dedup,
        } = prepared;
        // 转正：取消令牌随实例走，守卫不再负责取消。
        cancel_on_drop.disarm();
        let name = instance.config.name.clone();
        let config = instance.config.clone();
        let adapter = Arc::clone(&instance.adapter);
        let sub_cancel = instance.cancel.child_token();
        let store = Arc::clone(&self.store);

        let adapter_gate = Arc::clone(&adapter);
        let event_dedup_gate = Arc::clone(&event_dedup);
        let event_dedup_dispatch = event_dedup;
        let name_gate = name.clone();
        let config_gate = LiveChannelConfig {
            instances: Arc::clone(&self.instances),
            name: name.clone(),
            startup: Arc::clone(&config),
        };
        let ask_gate = Arc::clone(&self.ask);
        let event_tx = self.event_tx.clone();

        // Gated messages awaiting serial dispatch (session routing,
        // history backfill, receipts) — bounded like the incoming queue.
        let (dispatch_tx, dispatch_rx) = mpsc::channel::<super::DispatchItem>(256);
        let adapter_dispatch = Arc::clone(&adapter);
        let name_dispatch = name.clone();
        let config_dispatch = LiveChannelConfig {
            instances: Arc::clone(&self.instances),
            name: name.clone(),
            startup: Arc::clone(&config),
        };
        let store_dispatch = Arc::clone(&self.store);
        let obs_dispatch = Arc::clone(&self.obs);
        let kernel_dispatch = kernel.clone();
        let cancel_dispatch = sub_cancel.clone();

        // Spawn the gate loop: cheap per-message decisions only (access
        // control, mention check) with the reaction fired off-loop, so
        // slow dispatch work (history fetches, image downloads) can't
        // delay the ack reaction of whatever queued up behind it — up to
        // the dispatch queue's capacity, past which backpressure stalls
        // the gate by design. A /mention toggle still in dispatch can be
        // gated under the stale override; the window is milliseconds and
        // self-corrects on the next message.
        let gate_handle = tokio::spawn(async move {
            let mut incoming_rx = incoming_rx;
            loop {
                tokio::select! {
                    biased;
                    () = sub_cancel.cancelled() => {
                        info!(channel = %name_gate, "gate loop cancelled");
                        break;
                    }
                    Some(event) = incoming_rx.recv() => {
                        // Opt-in WS tap: runs before gating so dropped
                        // chatter and platform callbacks are all visible.
                        // Clone only when at least one subscriber listens.
                        if event_tx.receiver_count() > 0 {
                            let _ = event_tx.send(crate::channels::ChannelWireEvent {
                                channel: name_gate.clone(),
                                platform: config_gate.get().platform.name().to_string(),
                                event: event.clone(),
                            });
                        }
                        // 非 Message 事件在下方各分支移交（tokio::spawn）前判重；
                        // Message 留到 dispatch 出队后判重，队列尾被丢弃时不留键。
                        let non_message_hint =
                            if matches!(event, ChannelEvent::Message(_)) {
                                None
                            } else {
                                adapter_gate.event_dedup_hint(&event)
                            };
                        let msg = match event {
                            ChannelEvent::Message(msg) => msg,
                            // Raw passthrough frames feed WS subscribers only.
                            ChannelEvent::Raw { .. } => continue,
                            // Platform events and callbacks bypass access
                            // control / the mention requirement — they are
                            // not user chat messages (callbacks have their
                            // own admin check downstream). Handled off-loop
                            // so slow platform APIs (notification fans out
                            // to N admins, grant + card updates) can't stall
                            // chat processing; the resolve race is guarded
                            // by the store's conditional update.
                            ChannelEvent::DocPermissionApplied(req) => {
                                let (name, config, store, adapter) = (
                                    name_gate.clone(),
                                    config_gate.get(),
                                    Arc::clone(&store),
                                    Arc::clone(&adapter_gate),
                                );
                                tokio::spawn(async move {
                                    crate::channels::approval::handle_doc_permission_applied(
                                        &name, &config, &store, &adapter, req,
                                    ).await;
                                });
                                continue;
                            }
                            // Onboarding one-shot: the bot joined a chat.
                            // Feature toggle + chat lists first: disabled
                            // or excluded chats get no card. Off-loop (a
                            // send failure must not stall the gate); no
                            // user access control — the event only fires
                            // for chats the bot actually joined.
                            ChannelEvent::BotAddedToChat { chat_id } => {
                                let config = config_gate.get();
                                if config
                                    .disabled_events
                                    .iter()
                                    .any(|e| e == crate::channels::EVENT_WELCOME)
                                    || config.blocked_chats.contains(&chat_id)
                                    || (!config.allowed_chats.is_empty()
                                        && !config.allowed_chats.contains(&chat_id))
                                {
                                    debug!(channel = %name_gate, chat_id, "welcome card skipped (disabled or chat not allowed)");
                                    continue;
                                }
                                let (adapter, kernel_w) =
                                    (Arc::clone(&adapter_gate), kernel.clone());
                                tokio::spawn(async move {
                                    crate::channels::cards::welcome::send_welcome_card(
                                        &adapter,
                                        &kernel_w,
                                        &chat_id,
                                    )
                                    .await;
                                });
                                continue;
                            }
                            ChannelEvent::CardAction(action) => {
                                if should_skip_duplicate(&event_dedup_gate, non_message_hint) {
                                    info!(channel = %name_gate, "duplicate card action, skipped");
                                    continue;
                                }
                                let (name, config, store, adapter, kernel_weak, ask_reg) = (
                                    name_gate.clone(),
                                    config_gate.get(),
                                    Arc::clone(&store),
                                    Arc::clone(&adapter_gate),
                                    kernel.clone(),
                                    Arc::clone(&ask_gate),
                                );
                                tokio::spawn(async move {
                                    // Card-action gate: button clicks
                                    // bypass the message gate, so every
                                    // action first re-applies its user
                                    // rule (blocked / allowed_users /
                                    // chat_users) —
                                    // 除了 ext_ 触发器：权限归脚本自管，
                                    // 闸豁免（CardAction::bypasses_user_gate）。
                                    // Admin-gated surfaces (mb_*, doc
                                    // approvals) stack check_admin in
                                    // their own handlers.
                                    if !action.bypasses_user_gate() {
                                        if let Some(deny) = crate::channels::check_user_access(
                                            &config,
                                            &action.operator_open_id,
                                            action.chat_id.as_deref(),
                                        ) {
                                            crate::channels::approval::send_action_denial(
                                                &adapter, &action, deny,
                                            )
                                            .await;
                                            return;
                                        }
                                    }
                                    // 按钮命名空间路由：mb_* 归 mailbox
                                    // 管理面，act_*/bg_*/pg_*/ask_* 各归
                                    // 其动作面，cfg_* 归设置面板，ext_*
                                    // 归用户卡片触发器，其余归权限审批。
                                    let ns = action.value["action"].as_str().unwrap_or_default();
                                    if ns.starts_with("ask_") {
                                        let Some(kernel) = kernel_weak.upgrade() else {
                                            return;
                                        };
                                        ask_reg.handle_answer(&kernel, &adapter, &action).await;
                                    } else if ns.starts_with("mb_") {
                                        let Some(kernel) = kernel_weak.upgrade() else {
                                            return;
                                        };
                                        crate::channels::mailbox::handle_card_action(
                                            &name, &config, &kernel, &adapter, action,
                                        )
                                        .await;
                                    } else if ns.starts_with("act_") {
                                        let Some(kernel) = kernel_weak.upgrade() else {
                                            return;
                                        };
                                        crate::channels::obs::handle_stop_action(&kernel, &action);
                                    } else if ns.starts_with("bg_") {
                                        let Some(kernel) = kernel_weak.upgrade() else {
                                            return;
                                        };
                                        crate::channels::hub_handlers::handle_bg_action(
                                            &name, &kernel, &adapter, &action,
                                        )
                                        .await;
                                    } else if ns.starts_with("pg_") {
                                        let Some(kernel) = kernel_weak.upgrade() else {
                                            return;
                                        };
                                        crate::channels::hub_handlers::handle_sessions_action(
                                            &name, &config, &store, &kernel, &adapter, &action,
                                        )
                                        .await;
                                    } else if ns.starts_with("cfg_") {
                                        let Some(kernel) = kernel_weak.upgrade() else {
                                            return;
                                        };
                                        crate::channels::settings::handle_card_action(
                                            &name, &config, &kernel, &store, &adapter, action,
                                        )
                                        .await;
                                    } else if ns.starts_with("cron_") {
                                        let Some(kernel) = kernel_weak.upgrade() else {
                                            return;
                                        };
                                        crate::channels::cron_card::handle_card_action(
                                            &name, &config, &kernel, &adapter, action,
                                        )
                                        .await;
                                    } else if ns.starts_with("ext_") {
                                        let Some(kernel) = kernel_weak.upgrade() else {
                                            return;
                                        };
                                        crate::channels::card_trigger::handle_card_action(
                                            &name, &kernel, &adapter, &action,
                                        )
                                        .await;
                                    } else {
                                        crate::channels::approval::handle_card_action(
                                            &name, &config, &store, &adapter, action,
                                        )
                                        .await;
                                    }
                                });
                                continue;
                            }
                            // Doc comments: policy + content fetch run
                            // off-loop (spawned); the accepted trigger
                            // enters the serial dispatch path like any
                            // chat message. 判重留到 dispatch 出队：本臂不回写蓝队列则
                            // 不记键，切换窗口内的绿重投才不会被空键拦死。
                            ChannelEvent::DocCommentAdded(notice) => {
                                let (name, config, store, adapter, dispatch) = (
                                    name_gate.clone(),
                                    config_gate.get(),
                                    Arc::clone(&store),
                                    Arc::clone(&adapter_gate),
                                    dispatch_tx.clone(),
                                );
                                tokio::spawn(async move {
                                    crate::channels::comment::handle_doc_comment_added(
                                        &name,
                                        &config,
                                        &store,
                                        &adapter,
                                        &dispatch,
                                        notice,
                                        non_message_hint,
                                    )
                                    .await;
                                });
                                continue;
                            }
                            // Message reactions: feedback steered into the
                            // session (waking an idle one only when
                            // `wake_on_reaction` is on). The target lookup
                            // costs one platform GET, so it runs off-loop
                            // like doc comments.
                            ChannelEvent::MessageReaction(notice) => {
                                if should_skip_duplicate(&event_dedup_gate, non_message_hint) {
                                    info!(channel = %name_gate, "duplicate reaction event, skipped");
                                    continue;
                                }
                                let (name, config, store, adapter, kernel_w) = (
                                    name_gate.clone(),
                                    config_gate.get(),
                                    Arc::clone(&store),
                                    Arc::clone(&adapter_gate),
                                    kernel.clone(),
                                );
                                tokio::spawn(async move {
                                    crate::channels::hub_reaction::handle_message_reaction(
                                        &name, &config, &store, &kernel_w, &adapter, notice,
                                    ).await;
                                });
                                continue;
                            }
                        };
                        // Route to kernel
                        if kernel.upgrade().is_none() {
                            warn!("kernel gone, stopping gate loop");
                            break;
                        }
                        let gate_config = config_gate.get();
                        let (gate, reaction, watch_on) = gate_message(&gate_config, &store, &msg).await;
                        // Fire-and-forget: a slow reactions API must not
                        // stall the gate. Silent messages (no reaction
                        // decided) skip the spawn entirely.
                        if reaction.is_some() {
                            let adapter = Arc::clone(&adapter_gate);
                            let config = gate_config;
                            let react_msg = msg.clone();
                            tokio::spawn(async move {
                                send_gate_reaction(&adapter, &config, &react_msg, reaction).await;
                            });
                        }
                        if gate == Gate::Denied {
                            continue;
                        }
                        // Allow / NotAddressed: stateful handling stays
                        // serial, in arrival order, behind the gate. The
                        // gate-time watch snapshot travels along so the
                        // tee below never races a queued `/watch` toggle.
                        if dispatch_tx.send((msg, gate, watch_on, None)).await.is_err() {
                            break;
                        }
                    }
                    else => {
                        info!(channel = %name_gate, "incoming channel closed, exiting");
                        break;
                    }
                }
            }
        });

        // Spawn the dispatch loop: the serial heavy worker. Receipts,
        // session routing, history backfill and the cursor advance run
        // here in arrival order — exactly what the gate loop's predecessor
        // did after gating, just no longer in the reaction's way.
        let dispatch_handle = tokio::spawn(async move {
            let mut dispatch_rx = dispatch_rx;
            loop {
                tokio::select! {
                    biased;
                    () = cancel_dispatch.cancelled() => {
                        info!(channel = %name_dispatch, "dispatch loop cancelled");
                        break;
                    }
                    Some((msg, gate, watch_on, extra_hint)) = dispatch_rx.recv() => {
                        let Some(coord) = kernel_dispatch.upgrade() else {
                            warn!("kernel gone, stopping dispatch loop");
                            break;
                        };
                        // 出队后才记键：此后本臂内联执行 handler 到完成、不经过取消
                        // select，已记键的事件一定被本实例消费，对端重投才可安全抑制。
                        // gate 的 ack 表情在判重之前，蓝绿重投时可能多发一次（可接受取舍）。
                        let msg_hint = extra_hint.or_else(|| adapter_dispatch.message_dedup_hint(&msg));
                        if should_skip_duplicate(&event_dedup_dispatch, msg_hint) {
                            info!(channel = %name_dispatch, "duplicate message delivery, skipped");
                            continue;
                        }
                        // 热更视图：每条消息取当前 channel 配置（gate 参数
                        // 改动随 reload 即时生效，无需重启实例）。
                        let config = config_dispatch.get();
                        // Watch tee: in a watch-on chat every plain
                        // message (mention or not) is mirrored to the
                        // chat's own session. `watch_on` is the gate-time
                        // snapshot (whether to tee at all); the tee then
                        // re-reads the live row under the route lock
                        // before steering (see watch::mirror_message).
                        // Commands are control-plane — never mirrored.
                        if watch_on
                            && matches!(
                                parse_channel_command(msg.raw_text.as_deref()),
                                ChannelCommand::None
                            )
                        {
                            crate::channels::hub_watch::mirror_message(
                                &name_dispatch,
                                &store_dispatch,
                                &coord,
                                &msg,
                                config.platform.image_ref_tag(),
                            )
                            .await;
                        }
                        // Non-addressed chatter still counts as a mid-run
                        // post when it lands in a running session's
                        // conversation.
                        if gate == Gate::NotAddressed {
                            record_passive_receipt(
                                &name_dispatch,
                                &config,
                                &store_dispatch,
                                &obs_dispatch,
                                &msg,
                                |sid| coord.is_session_running(sid),
                            )
                            .await;
                            continue;
                        }
                        let handled = handle_incoming_message(
                            &name_dispatch,
                            &config,
                            &store_dispatch,
                            coord,
                            msg.clone(),
                            &obs_dispatch,
                            &adapter_dispatch,
                        ).await;
                        // Advance the cursor only after a successfully
                        // handled message; a failed trigger consumed
                        // nothing (a history fetch failing mid-handle
                        // still skips its window — best-effort).
                        if handled.is_ok() {
                            advance_history_cursor(
                                &config,
                                &store_dispatch,
                                &name_dispatch,
                                &msg,
                            )
                            .await;
                        }
                        match handled {
                            Ok(Some(reply_text)) => {
                                let rit = resolve_reply_in_thread(
                                    &store_dispatch,
                                    &config,
                                    &msg,
                                )
                                .await;
                                let reply_msg_id = command_reply_anchor(
                                    &msg,
                                    rit,
                                    &parse_channel_command(msg.raw_text.as_deref()),
                                );
                                let adapter = Arc::clone(&adapter_dispatch);
                                tokio::spawn(async move {
                                    if let Err(e) = send_command_reply(
                                        &adapter,
                                        &msg,
                                        reply_msg_id,
                                        reply_text,
                                    )
                                    .await
                                    {
                                        error!(error = %e, "failed to send command reply");
                                    }
                                });
                            }
                            Ok(None) => {}
                            Err(e) => {
                                error!(error = %e, "failed to handle incoming message");
                            }
                        }
                    }
                    else => {
                        info!(channel = %name_dispatch, "dispatch channel closed, exiting");
                        break;
                    }
                }
            }
        });

        let name_done = name.clone();
        // 三环收尾 watcher：句柄登记进实例，`stop_instance` await 它
        // 确保旧任务真正退出后才放行同名新实例。
        let done = tokio::spawn(async move {
            let _ = recv_handle.await;
            let _ = gate_handle.await;
            let _ = dispatch_handle.await;
            info!(channel = %name_done, "channel instance fully shut down");
        });
        instance.done = Some(done);

        self.instances.insert(name, instance);
    }

    /// 停掉单个实例：从实例表移除、取消接收三环并 await 其终止
    /// （超时记 warn 继续——不让赖着不退的实例堵死 reload）。
    /// 实例缺席是 no-op。
    pub(super) async fn stop_instance(&self, name: &str) {
        // 先 cancel 后摘除（review S6）：等退出的窗口内实例仍在表里——
        // in-flight 回复照常路由（不按 instance gone 丢弃），gate 读到
        // 的仍是热更后的活配置而非 startup 旧快照。摘除后紧随的同名
        // Start/Rebuild 不会拉出双实例并发窗口（telegram 同 token 双
        // poller 409、飞书重推重复消息）。
        let Some((cancel, done)) = self.instances.get_mut(name).map(|mut entry| {
            info!(channel = %name, "stopping channel instance");
            (entry.cancel.clone(), entry.done.take())
        }) else {
            return;
        };
        cancel.cancel();
        if let Some(mut done) = done {
            if tokio::time::timeout(STOP_AWAIT_TIMEOUT, &mut done)
                .await
                .is_err()
            {
                warn!(
                    channel = %name,
                    "channel instance did not shut down within {STOP_AWAIT_TIMEOUT:?}; aborting"
                );
                done.abort();
            }
        }
        self.instances.remove(name);
    }

    /// 探活失败的清场：取消并等 receiver 退出（超时兜底 abort），不留
    /// 孤儿任务。gate/dispatch 尚未 spawn，无其它残留。
    async fn discard_prepared(prepared: PreparedInstance) {
        prepared.instance.cancel.cancel();
        let mut recv_handle = prepared.recv_handle;
        if tokio::time::timeout(STOP_AWAIT_TIMEOUT, &mut recv_handle)
            .await
            .is_err()
        {
            warn!("probed-out instance receiver did not exit in time; aborting");
            recv_handle.abort();
        }
    }

    /// 凭据重建（蓝绿式）：新实例先只拉起 receiver 探活（不接入消息
    /// 处理、不动旧实例），就绪才停旧实例（await 终止）转正；失败/
    /// 超时停掉新实例、旧连接原样保留并报错。坏凭据不再先杀好连接——
    /// ws 凭据错误在 receiver 里无限重试永不上浮，`await_ready` 是
    /// 唯一的诚实信号。
    pub(super) async fn rebuild_instance(
        &self,
        config: ChannelConfig,
        token: CancellationToken,
        kernel: std::sync::Weak<Kernel>,
    ) -> Result<()> {
        let name = config.name.clone();
        // resume_pending=true：接班 receiver 续传在途消息——旧实例刚
        // 停，服务端未确认的更新是重建窗口的在途消息，skip_backlog
        // 会把它们确认丢弃（review M1）。
        let prepared = self.prepare_instance(config, token, kernel, true).await?;
        if prepared
            .instance
            .adapter
            .await_ready(REBUILD_PROBE_TIMEOUT)
            .await
        {
            info!(channel = %name, "rebuild probe ready; switching over");
            // 先等旧实例三环退尽再转正：同名双实例并发窗口（telegram
            // 同 token 双 poller 409、飞书重推重复消息）就此封死。
            self.stop_instance(&name).await;
            self.activate_instance(prepared);
            Ok(())
        } else {
            warn!(
                channel = %name,
                "rebuild probe failed; keeping old connection"
            );
            Self::discard_prepared(prepared).await;
            Err(crate::types::KernelError::config(format!(
                "channel `{name}` credential rebuild failed the readiness probe \
                 (bad credentials or platform unreachable); old connection kept"
            )))
        }
    }

    /// 热启动（reconcile 的 Start 分支）：拉起 receiver 后先探活再
    /// 转正——新增/重新启用的 channel 凭据错误时不再谎报「已启动」
    /// （凭据错误在 receiver 里无限重试永不上浮）。探活失败撤掉
    /// 新实例并报错，由调用方以旧配置 reconcile 回滚。启动路径
    /// （[`Self::start_all`]）不探活：daemon 启动不该被平台可达性
    /// 卡住，receiver 自重试自愈。
    pub(super) async fn start_instance_probed(
        &self,
        config: ChannelConfig,
        token: CancellationToken,
        kernel: std::sync::Weak<Kernel>,
    ) -> Result<()> {
        let name = config.name.clone();
        let prepared = self.prepare_instance(config, token, kernel, false).await?;
        if prepared
            .instance
            .adapter
            .await_ready(REBUILD_PROBE_TIMEOUT)
            .await
        {
            self.activate_instance(prepared);
            Ok(())
        } else {
            warn!(channel = %name, "start probe failed; instance not activated");
            Self::discard_prepared(prepared).await;
            Err(crate::types::KernelError::config(format!(
                "channel `{name}` failed the readiness probe on start \
                 (bad credentials or platform unreachable)"
            )))
        }
    }
}
