use crate::event::{Event, ModelEvent};
use crate::kernel::Kernel;

use crate::types::{ContentBlock, Result, SessionId};
use dashmap::DashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

pub(crate) mod btw;
#[cfg(test)]
#[path = "btw_test.rs"]
mod btw_test;
pub(crate) mod command;
pub(crate) mod context;
pub(crate) mod deliver;
pub(crate) mod delivery_pool;
pub(crate) mod gate;
pub(crate) mod handlers;
pub(crate) mod reaction;
pub(crate) mod routing;
pub(crate) mod watch;

#[cfg(test)]
#[path = "stress_test.rs"]
mod stress_tests;

use crate::channels::delivery_pool::{DeliveryJob, DeliveryPool};
use crate::channels::hub_command::{parse_channel_command, ChannelCommand};
use crate::channels::hub_context::{
    advance_history_cursor, prepare_trigger, record_passive_receipt, TriggerKind,
};
use crate::channels::hub_deliver::send_command_reply;
use crate::channels::hub_gate::{gate_message, send_gate_reaction, Gate};
use crate::channels::hub_handlers::handle_incoming_message;
use crate::channels::hub_routing::{command_reply_anchor, resolve_reply_in_thread};

use crate::channels::{
    ask::AskCardRegistry, obs::ObsTracker, ChannelConfig, ChannelEvent, ChannelInfo,
    ChannelMessage, ChannelStatus, ChannelStore, PlatformAdapter, SessionRouting,
};

const STATUS_IDLE: u8 = 0;

const STATUS_CONNECTING: u8 = 1;

const STATUS_ERROR: u8 = 3;

/// 蓝绿重建的探活超时：新实例首次 ws 连通（或明确失败）的等待上限。
/// 凭据错误时 receiver 无限重试不上浮，`await_ready` 是唯一诚实信号。
const REBUILD_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// `stop_instance` 等待接收三环（receiver/gate/dispatch）退出的上限。
/// 超时记 warn 继续——不让一个赖着不退的实例堵死整个 reload。
const STOP_AWAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 已拉起 receiver、尚未接入消息处理（gate/dispatch）的实例——
/// 蓝绿重建的「绿」侧与常规启动的公共前半段产物。探活成功由
/// [`ChannelHub::activate_instance`] 转正；失败直接 cancel，缓冲在
/// incoming 队列里的事件随实例一并丢弃。
struct PreparedInstance {
    instance: ChannelInstance,
    incoming_rx: mpsc::Receiver<ChannelEvent>,
    recv_handle: tokio::task::JoinHandle<()>,
    kernel: std::sync::Weak<Kernel>,
}

/// 测试接缝：替代 `build_adapter` 的工厂——reconcile 的重建探活
/// 需要就绪信号可控的 mock（真 adapter 的 `await_ready` 依赖真实网络）。
/// 第二个参数是 `resume_pending`（蓝绿重建的接班 receiver 续传在途
/// 消息，见 [`build_adapter`]）——测试可断言 rebuild/start 的传值。
#[cfg(test)]
type AdapterFactory = Arc<
    dyn Fn(
            &crate::channels::PlatformConfig,
            bool,
        ) -> std::result::Result<Arc<dyn PlatformAdapter>, crate::channels::ChannelError>
        + Send
        + Sync,
>;

/// Watchdog sweep interval for dead-session status cards.
const WATCHDOG_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_mins(1);

/// The forwarder's bus queue: sized for bursts (the default listener
/// capacity is 256). Platform I/O runs on per-session workers, but a
/// flood can still outpace this bookkeeping loop — headroom converts
/// silent drops into queued latency.
const FORWARDER_QUEUE_CAPACITY: usize = 4096;

/// Routing-gate cache retention (positive entries; negatives use a much
/// shorter TTL inline in `routing_for`). Also the eviction granularity —
/// stale entries are dropped on the watchdog tick.
const ROUTING_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// 心跳 PATCH 在飞标记的复位 guard：panic/取消等任何退出路径都不会
/// 把标记卡在 true 让心跳永久停摆（评审复核 #6）。
struct ResetOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for ResetOnDrop {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Heartbeat interval for refreshing live status cards. Long tool calls
/// emit no events, so event-driven `PATCHes` stop and the card looks frozen
/// (elapsed stuck at the last patch) — this keeps it visibly alive.
const LIVE_CARD_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// A running channel instance.
pub(crate) struct ChannelInstance {
    pub(crate) config: ChannelConfig,
    status: Arc<AtomicU8>,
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
            config,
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
            config,
            status: Arc::new(AtomicU8::new(STATUS_IDLE)),
            adapter,
            cancel,
            done: None,
        }
    }
}

/// 热更视图：每消息从实例表取当前配置——reload 的 reconcile 会就地
/// 更新 `instance.config`（gate 参数热更，ws 不断连）；实例缺席
/// （停止中）退回启动快照。
#[derive(Clone)]
struct LiveChannelConfig {
    instances: Arc<DashMap<String, ChannelInstance>>,
    name: String,
    startup: ChannelConfig,
}

impl LiveChannelConfig {
    fn get(&self) -> ChannelConfig {
        self.instances
            .get(&self.name)
            .map_or_else(|| self.startup.clone(), |instance| instance.config.clone())
    }
}

/// reload 对单个 channel 的动作。
#[derive(Debug, PartialEq, Eq)]
enum ReconcileAction {
    /// 运行中缺这个实例：探活式热启动
    Start,
    /// 凭据/平台变了：蓝绿重建
    Rebuild,
    /// 其余差异：就地换配置，连接不动
    Update,
    /// 无差异
    None,
}

/// Manages the lifecycle of all platform channels and routes incoming
/// messages to the kernel.
pub struct ChannelHub {
    store: Arc<dyn ChannelStore>,
    instances: Arc<DashMap<String, ChannelInstance>>,
    obs: Arc<ObsTracker>,
    ask: Arc<AskCardRegistry>,
    #[cfg(test)]
    adapter_factory: std::sync::Mutex<Option<AdapterFactory>>,
}

impl ChannelHub {
    pub fn new(store: Arc<dyn ChannelStore>) -> Self {
        Self {
            store,
            instances: Arc::new(DashMap::new()),
            obs: Arc::new(ObsTracker::new()),
            ask: Arc::new(AskCardRegistry::new()),
            #[cfg(test)]
            adapter_factory: std::sync::Mutex::new(None),
        }
    }

    /// 测试用：注入 adapter 工厂（reconcile 重建探活的可控 mock）。
    #[cfg(test)]
    pub(crate) fn set_adapter_factory(&self, factory: AdapterFactory) {
        *self.adapter_factory.lock().unwrap() = Some(factory);
    }

    /// Channel mapping store（`ext_route` 的 pseudo-channel 映射复用）。
    pub fn store(&self) -> Arc<dyn ChannelStore> {
        Arc::clone(&self.store)
    }

    /// Resolve a channel instance: explicit name, or the sole running
    /// channel of the requested platform.
    pub(crate) fn resolve_channel(
        &self,
        channel: Option<&str>,
        platform: &str,
    ) -> Result<(
        String,
        crate::channels::ChannelConfig,
        Arc<dyn crate::channels::PlatformAdapter>,
    )> {
        match channel {
            Some(name) => {
                let entry = self.instances.get(name).ok_or_else(|| {
                    crate::types::KernelError::Config(format!("no such channel: `{name}`"))
                })?;
                Ok((
                    name.to_string(),
                    entry.config.clone(),
                    Arc::clone(&entry.adapter),
                ))
            }
            None => {
                let matches: Vec<_> = self
                    .instances
                    .iter()
                    .filter(|e| e.config.platform.name_is(platform))
                    .map(|e| (e.key().clone(), e.config.clone(), Arc::clone(&e.adapter)))
                    .collect();
                match matches.as_slice() {
                    [] => Err(crate::types::KernelError::Config(format!(
                        "no {platform} channel is running"
                    ))),
                    [one] => Ok(one.clone()),
                    _ => Err(crate::types::KernelError::Config(format!(
                        "multiple {platform} channels are running — pass --channel"
                    ))),
                }
            }
        }
    }

    /// Start all enabled channels from the given configurations.
    /// If a channel with the same name already exists, it is skipped.
    /// `intake`：各实例接收三环（receiver/gate/dispatch）的父 token——
    /// 关停第一步即被取消（outside-in：先关入口）；`shutdown`：outbound
    /// 投递链（事件 forwarder → delivery pool）的父 token，活到终态
    /// 事件投完才被取消。
    pub async fn start_all(
        &self,
        intake: CancellationToken,
        shutdown: CancellationToken,
        configs: Vec<ChannelConfig>,
        kernel: std::sync::Weak<Kernel>,
    ) -> Result<()> {
        let mut errors = Vec::new();
        for config in configs {
            if !config.enabled {
                info!(channel = %config.name, "skipping disabled channel");
                continue;
            }
            if self.instances.contains_key(&config.name) {
                warn!(channel = %config.name, "channel already running, skipping");
                continue;
            }
            if let Err(e) = self
                .start_instance(config, intake.child_token(), kernel.clone())
                .await
            {
                error!(error = %e, "failed to start channel");
                errors.push(e);
            }
        }

        // Start the global event forwarder if we have a kernel with an event bus.
        if let Some(coord) = kernel.upgrade() {
            if let Some(bus) = coord.event_bus() {
                self.start_event_forwarder(bus, shutdown.child_token(), kernel.clone())
                    .await;
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(crate::types::KernelError::storage(format!(
                "{} channels failed to start: {}",
                errors.len(),
                errors
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )))
        }
    }

    /// adapter 构造收口：测试可注入工厂（重建探活需要就绪信号可控的
    /// mock——真 adapter 的 `await_ready` 依赖真实网络），生产恒走
    /// [`build_adapter`]。
    #[allow(clippy::unused_self)] // 测试分支要读浅拷贝的 `adapter_factory`
    fn make_adapter(
        &self,
        platform: &crate::channels::PlatformConfig,
        resume_pending: bool,
    ) -> std::result::Result<Arc<dyn PlatformAdapter>, crate::channels::ChannelError> {
        #[cfg(test)]
        if let Some(factory) = self.adapter_factory.lock().unwrap().clone() {
            return factory(platform, resume_pending);
        }
        build_adapter(platform, resume_pending)
    }

    async fn start_instance(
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
                config,
                status,
                adapter,
                cancel: token,
                done: None,
            },
            incoming_rx,
            recv_handle,
            kernel,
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
        } = prepared;
        let name = instance.config.name.clone();
        let config = instance.config.clone();
        let adapter = Arc::clone(&instance.adapter);
        let sub_cancel = instance.cancel.child_token();
        let store = Arc::clone(&self.store);

        let adapter_gate = Arc::clone(&adapter);
        let name_gate = name.clone();
        let config_gate = LiveChannelConfig {
            instances: Arc::clone(&self.instances),
            name: name.clone(),
            startup: config.clone(),
        };
        let ask_gate = Arc::clone(&self.ask);

        // Gated messages awaiting serial dispatch (session routing,
        // history backfill, receipts) — bounded like the incoming queue.
        let (dispatch_tx, dispatch_rx) = mpsc::channel::<(ChannelMessage, Gate, bool)>(256);
        let adapter_dispatch = Arc::clone(&adapter);
        let name_dispatch = name.clone();
        let config_dispatch = LiveChannelConfig {
            instances: Arc::clone(&self.instances),
            name: name.clone(),
            startup: config.clone(),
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
                        let msg = match event {
                            ChannelEvent::Message(msg) => msg,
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
                            // chat message.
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
                                        &name, &config, &store, &adapter, &dispatch, notice,
                                    ).await;
                                });
                                continue;
                            }
                            // Message reactions: feedback steered into the
                            // RUNNING session only (never a trigger). The
                            // target lookup costs one platform GET, so it
                            // runs off-loop like doc comments.
                            ChannelEvent::MessageReaction(notice) => {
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
                        if dispatch_tx.send((msg, gate, watch_on)).await.is_err() {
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
                    Some((msg, gate, watch_on)) = dispatch_rx.recv() => {
                        let Some(coord) = kernel_dispatch.upgrade() else {
                            warn!("kernel gone, stopping dispatch loop");
                            break;
                        };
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
    async fn stop_instance(&self, name: &str) {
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
    async fn rebuild_instance(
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
    async fn start_instance_probed(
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

    /// reload 对单个 channel 的动作：缺实例就起、凭据变了才重建（唯一断
    /// ws 的分支）、其余差异就地换配置、没差异不动。
    fn reconcile_action(&self, config: &ChannelConfig) -> ReconcileAction {
        match self.instances.get(&config.name) {
            None => ReconcileAction::Start,
            Some(instance) if instance.config.platform != config.platform => {
                ReconcileAction::Rebuild
            }
            Some(instance) if instance.config != *config => ReconcileAction::Update,
            Some(_) => ReconcileAction::None,
        }
    }

    /// 配置热更的 channel 对账（`docs/design/config-hot-reload.md`
    /// §3 B 类）：以运行实例为准向
    /// `target` 收敛——
    /// - 删除 / enabled 翻 off：stop 该实例（await 三环终止，超时兜底）；
    /// - 新增 / enabled 翻 on：探活式热启动（[`Self::start_instance_probed`]，
    ///   坏凭据不再谎报「已启动」）；
    /// - 凭据（platform）变更：蓝绿重建（[`Self::rebuild_instance`]，
    ///   仅此处断 ws——且探活失败时旧连接原样保留）；
    /// - 其余字段差异：就地替换 `instance.config`（A 类热更，gate/dispatch
    ///   每消息现读，ws 零断连）。
    ///
    /// 返回所有 start 失败的聚合错误；已成功的操作不回滚（调用方
    /// 负责以旧配置再次 reconcile 回滚）。
    pub async fn reconcile(
        &self,
        intake: &CancellationToken,
        target: &[ChannelConfig],
        kernel: std::sync::Weak<Kernel>,
    ) -> Result<()> {
        // 先停：运行中但 target 里不存在或已禁用的实例。
        let running: Vec<String> = self
            .instances
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for name in running {
            let keep = target.iter().any(|c| c.name == name && c.enabled);
            if !keep {
                self.stop_instance(&name).await;
            }
        }

        let mut errors = Vec::new();
        for config in target.iter().filter(|c| c.enabled) {
            match self.reconcile_action(config) {
                ReconcileAction::Start => {
                    if let Err(e) = self
                        .start_instance_probed(config.clone(), intake.child_token(), kernel.clone())
                        .await
                    {
                        error!(channel = %config.name, error = %e, "failed to start channel on reload");
                        errors.push(e);
                    }
                }
                ReconcileAction::Rebuild => {
                    info!(channel = %config.name, "channel credentials changed; rebuilding instance (blue-green)");
                    if let Err(e) = self
                        .rebuild_instance(config.clone(), intake.child_token(), kernel.clone())
                        .await
                    {
                        error!(channel = %config.name, error = %e, "failed to rebuild channel on reload");
                        errors.push(e);
                    }
                }
                ReconcileAction::Update => {
                    info!(channel = %config.name, "channel config hot-applied");
                    if let Some(mut instance) = self.instances.get_mut(&config.name) {
                        instance.config = config.clone();
                    }
                }
                ReconcileAction::None => {}
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(crate::types::KernelError::config(format!(
                "{} channels failed to apply: {}",
                errors.len(),
                errors
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )))
        }
    }

    /// Start a single background task that subscribes to the global event bus
    /// and forwards model/system events for all channel-backed sessions.
    async fn start_event_forwarder(
        &self,
        event_bus: Arc<crate::comms::EventBus>,
        token: CancellationToken,
        kernel: std::sync::Weak<Kernel>,
    ) {
        let store = Arc::clone(&self.store);
        let instances = Arc::clone(&self.instances);
        let obs = Arc::clone(&self.obs);
        let ask = Arc::clone(&self.ask);

        tokio::spawn(async move {
            // `ToolCallDelta` floods (e.g. thousands of argument deltas for a
            // large file write) would overflow this listener's queue while
            // the loop is busy, silently dropping text `Chunk`/`End` events
            // (bus delivery is try_send). The forwarder never consumes
            // deltas, so filter them out at the source.
            let mut rx = event_bus.subscribe_all_filtered_with_capacity(
                FORWARDER_QUEUE_CAPACITY,
                |envelope| {
                    !matches!(
                        envelope.event,
                        Event::Model(ModelEvent::ToolCallDelta { .. })
                    )
                },
            );
            // 平台 IO 与投递状态全部收进每会话 actor（delivery_pool）；
            // 本循环只剩分派与全局 tick，不做任何网络调用——2026-08-21
            // 洪峰事故的根修。
            let pool = DeliveryPool::new(
                Arc::clone(&obs),
                Arc::clone(&ask),
                Arc::clone(&store),
                Arc::clone(&instances),
                kernel.clone(),
                token.clone(),
            );
            // 路由门禁：无路由的会话（TUI/CLI/cron）不派发给 actor。
            // 短 TTL 缓存（含负结果）避免每事件一次 sqlite 读；投递侧
            // （actor 内）总是新鲜重读，此处用快照不构成锚点风险。
            let routing_cache: DashMap<
                SessionId,
                (Option<Arc<SessionRouting>>, std::time::Instant),
            > = DashMap::new();
            // 心跳 PATCH 在飞标记（评审 nit #6）：上一次还没跑完就不再
            // 叠加 spawn，挂起的 PATCH 不会堆积任务。
            let refresh_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
            // 死亡清扫在飞标记（终审 #1：清扫给每张死卡做 PATCH/表情等
            // 平台 IO，必须和心跳一样移出本循环——内联就是事故根机制）。
            let sweep_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut watchdog = tokio::time::interval(WATCHDOG_SWEEP_INTERVAL);
            watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut live_refresh = tokio::time::interval(LIVE_CARD_REFRESH_INTERVAL);
            live_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    () = token.cancelled() => break,
                    // Ticks yield to queued events (guard disables the arm
                    // under `biased`): terminal events flip the conductor's
                    // state mirror to Idle the instant they are emitted, but
                    // this loop may not have processed them yet — judging
                    // liveness (obs dead-card sweep) before draining the
                    // queue could sweep live sessions' cards. The reply
                    // settle path has the same guard per-actor (delivery_pool).
                    // Sustained flow defers ticks (MissedTickBehavior::Skip);
                    // they catch up when traffic quiets.
                    _ = live_refresh.tick(), if rx.is_empty() => {
                        if !rx.is_empty() {
                            continue;
                        }
                        // Live-card heartbeat off-loop: obs state is
                        // DashMap-sharded; a racing heartbeat PATCH only
                        // costs a seconds-stale render that self-heals on
                        // the next update. Keeps the loop free of PATCH
                        // bursts after a flood (91 stale cards ≈ a minute
                        // of inline PATCHes — exactly what killed it).
                        if refresh_in_flight
                            .swap(true, std::sync::atomic::Ordering::AcqRel)
                        {
                            continue;
                        }
                        let guard = ResetOnDrop(Arc::clone(&refresh_in_flight));
                        let obs = Arc::clone(&obs);
                        tokio::spawn(async move {
                            let _guard = guard;
                            obs.refresh_stale(LIVE_CARD_REFRESH_INTERVAL).await;
                        });
                    }
                    _ = watchdog.tick(), if rx.is_empty() => {
                        if !rx.is_empty() {
                            continue;
                        }
                        // 顺手驱逐路由缓存的过期项（cron/subagent churn，
                        // 防无界缓慢增长——评审 should-fix #2）。
                        routing_cache
                            .retain(|_, (_, at)| at.elapsed() < ROUTING_CACHE_TTL);
                        // 死亡清扫移出循环（终审 #1：每张死卡一次 PATCH+
                        // 表情，内联执行 = 事故根机制复刻）。判活谓词同
                        // 时看 conductor 镜像、actor 队列/在飞（终审 #2）
                        // 与 actor 持有的回复 buffer（终审 #2 双重结算）：
                        // 有投递状态的一律不是孤儿卡，归 actor 结算。
                        if sweep_in_flight
                            .swap(true, std::sync::atomic::Ordering::AcqRel)
                        {
                            continue;
                        }
                        let guard = ResetOnDrop(Arc::clone(&sweep_in_flight));
                        let obs = Arc::clone(&obs);
                        let pool = pool.clone();
                        let kernel = kernel.clone();
                        tokio::spawn(async move {
                            let _guard = guard;
                            // Kernel gone = 关闭中，不扫。
                            if let Some(k) = kernel.upgrade() {
                                obs.sweep_dead_sessions(|sid| {
                                    k.is_session_running(sid)
                                        || !pool.is_quiet(sid)
                                        || pool.has_buffer(sid)
                                })
                                .await;
                            }
                        });
                    }
                    Some((session_id, envelope)) = rx.recv() => {
                        // Forwarder liveness breadcrumb (trace level): the
                        // task processes every event on one loop — if it
                        // ever hangs/panics, all channel replies silently
                        // stop, and this is the only tell.
                        tracing::trace!(
                            session_id = %session_id.0,
                            event = ?std::mem::discriminant(&envelope.event),
                            "channel forwarder event"
                        );
                        // 门禁：无路由的会话不派发。事件的一切处理
                        // （记账/obs/ask/typing/投递）都在 actor 内闭环。
                        let Some(routing) =
                            routing_for(&store, &routing_cache, &session_id).await
                        else {
                            continue;
                        };
                        // Watch observers get no channel voice at all:
                        // withholding their events from the delivery pool
                        // is the single chokepoint that suppresses status
                        // cards, typing, ask cards, reply delivery and
                        // subscriber notify in one place.
                        if routing.is_watch() {
                            continue;
                        }
                        pool.dispatch(
                            &session_id,
                            DeliveryJob {
                                routing,
                                event: envelope.event,
                            },
                        );
                    }
                }
            }

            info!("channel event forwarder exited");
        });
    }

    /// List current channel states.
    pub fn list_channels(&self) -> Vec<ChannelInfo> {
        self.instances
            .iter()
            .map(|entry| {
                let instance = entry.value();
                ChannelInfo {
                    name: instance.config.name.clone(),
                    status: match instance.status.load(Ordering::Relaxed) {
                        STATUS_CONNECTING => ChannelStatus::Connecting,
                        STATUS_ERROR => ChannelStatus::Error,
                        _ => ChannelStatus::Idle,
                    },
                }
            })
            .collect()
    }

    /// `yomi channel new-thread`: post an anchor message in `chat_id` and
    /// fire a `/thread`-style one-shot trigger off it — the task runs in a
    /// fresh session keyed by the anchor, and the run's replies open the
    /// platform thread under it. `title` sets a short root text and posts
    /// the task as the thread's opener (default: the task text is the
    /// root). Returns the session id, anchor id and jump link.
    pub async fn create_thread_in_chat(
        &self,
        kernel: &Kernel,
        channel: Option<&str>,
        platform: &str,
        chat_id: &str,
        title: Option<&str>,
        text: &str,
    ) -> Result<serde_json::Value> {
        let (name, config, adapter) = self.resolve_channel(channel, platform)?;
        // Threads are a Feishu capability for now.
        if !matches!(
            config.platform,
            crate::channels::PlatformConfig::Feishu { .. }
        ) {
            return Err(crate::types::KernelError::Config(format!(
                "channel `{name}` does not support threads"
            )));
        }

        // 1. The anchor (thread root): the task text, or the short title.
        let root_id = adapter
            .send_message(
                chat_id,
                vec![ContentBlock::Text {
                    text: title.unwrap_or(text).to_string(),
                }],
                None,
            )
            .await?
            .ok_or_else(|| {
                crate::types::KernelError::Io("platform returned no anchor message id".into())
            })?;
        // 2. With an explicit title, the task itself opens the thread.
        if title.is_some() {
            adapter
                .send_message(
                    chat_id,
                    vec![ContentBlock::Text {
                        text: text.to_string(),
                    }],
                    Some(&root_id),
                )
                .await?;
        }

        // 3. A synthetic top-level trigger keyed by (and anchored to) the
        // anchor message — the `/thread` flow minus its human message.
        let now = chrono::Utc::now();
        let msg = ChannelMessage {
            external_chat_id: chat_id.to_string(),
            external_user_id: "yomi-cli".to_string(),
            external_message_id: Some(root_id.clone()),
            is_mention: true,
            raw_text: Some(text.to_string()),
            content: vec![],
            image_keys: vec![],
            thread_id: None,
            root_id: None,
            parent_id: None,
            is_group: true,
            create_time: Some(now.timestamp_millis()),
            doc_comment: None,
        };
        send_gate_reaction(
            &adapter,
            &config,
            &msg,
            Some(config.platform.ack_reaction()),
        )
        .await;
        let (sid, mut blocks) = prepare_trigger(
            &name,
            &config,
            &self.store,
            kernel,
            &adapter,
            &self.obs,
            &msg,
            TriggerKind::OneShotThread,
        )
        .await?;
        kernel.note_title_input(&sid, text);
        // The thread opens with this steer — synthesize the same identity
        // metadata header a human message would carry, else the agent
        // sees a bare "[From User] <task>" with no sender/chat anchor.
        let header = crate::channels::header::metadata_header(
            &now.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            crate::channels::header::HeaderSender::Label("yomi-cli"),
            chat_id,
            &root_id,
            None,
            None,
            "feishu",
        );
        blocks.push(ContentBlock::Text {
            text: format!("{header}\n{text}"),
        });
        kernel.send_steer(&sid, blocks).await;

        Ok(serde_json::json!({
            "session_id": sid.0,
            "channel": name,
            "chat_id": chat_id,
            "root_id": root_id,
            // The thread opens with the run's first in-thread reply, so a
            // thread link can't exist yet — the anchor's message link is
            // where the thread will appear (Feishu backfills thread_id on
            // the root then).
            "thread_url": adapter.message_link(chat_id, &root_id).await,
        }))
    }

    /// Get routing info and adapter for a session.
    pub async fn get_routing_for_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<(SessionRouting, Arc<dyn PlatformAdapter>)>> {
        let routing = match self.store.find_routing_by_session(session_id).await? {
            Some(r) => r,
            None => return Ok(None),
        };

        let adapter = if let Some(instance) = self.instances.get(&routing.channel_name) {
            Arc::clone(&instance.adapter)
        } else {
            return Ok(None);
        };

        Ok(Some((routing, adapter)))
    }

    /// Check whether a session is routed from an external channel, regardless
    /// of whether the channel instance is currently running.
    pub async fn is_channel_session(&self, session_id: &SessionId) -> bool {
        matches!(
            self.store.find_routing_by_session(session_id).await,
            Ok(Some(_))
        )
    }

    /// Whether the channel this session routes to can render cards —
    /// the `ask_user` question card exists only on such surfaces (text
    /// platforms keep the tool blocked to avoid the 2-minute timeout).
    /// `false` for unrouted sessions and unknown channels alike.
    pub async fn session_channel_supports_cards(&self, session_id: &SessionId) -> bool {
        let Ok(Some(routing)) = self.store.find_routing_by_session(session_id).await else {
            return false;
        };
        self.instances
            .get(&routing.channel_name)
            .is_some_and(|instance| instance.adapter.supports_status_card())
    }
}

/// Routing gate lookup with a short TTL cache: keeps the demux loop off
/// sqlite under floods. Hits and *misses* are both cached (unrouted
/// sessions — TUI/CLI/subagent — would otherwise cost a store read per
/// event). Only a *gate* plus a display snapshot — delivery paths always
/// re-read fresh inside the session actor, so a stale snapshot can never
/// mis-anchor a reply.
async fn routing_for(
    store: &Arc<dyn ChannelStore>,
    cache: &DashMap<SessionId, (Option<Arc<SessionRouting>>, std::time::Instant)>,
    session_id: &SessionId,
) -> Option<Arc<SessionRouting>> {
    // 分级 TTL（评审 should-fix #3）：正结果 2s，负结果 250ms——负缓存
    // 若遮住一个刚建好路由的会话，会在门禁处吞掉它整个 run（连 actor
    // 都不会创建，巡检也救不回来）；250ms 把理论窗口压到近零，同时仍
    // 把 subagent/TUI 会话的查询压到每秒几次。
    const POS_TTL: std::time::Duration = std::time::Duration::from_secs(2);
    const NEG_TTL: std::time::Duration = std::time::Duration::from_millis(250);
    if let Some(entry) = cache.get(session_id) {
        let (routing, at) = entry.value();
        let ttl = if routing.is_some() { POS_TTL } else { NEG_TTL };
        if at.elapsed() < ttl {
            return routing.clone();
        }
    }
    match store.find_routing_by_session(session_id).await {
        Ok(found) => {
            let found = found.map(Arc::new);
            cache.insert(
                session_id.clone(),
                (found.clone(), std::time::Instant::now()),
            );
            found
        }
        Err(e) => {
            // 瞬时错误不缓存（下个事件重试），但本轮按无路由跳过。
            error!(error = %e, "failed to look up routing for session");
            None
        }
    }
}

fn build_adapter(
    platform: &crate::channels::PlatformConfig,
    resume_pending: bool,
) -> std::result::Result<Arc<dyn PlatformAdapter>, crate::channels::ChannelError> {
    match platform {
        #[cfg(feature = "telegram")]
        crate::channels::PlatformConfig::Telegram { token } => Ok(Arc::new(
            // 蓝绿重建的接班 receiver 续传在途消息（服务端确认位点即
            // 旧实例处理位点），不能像冷启动那样 skip_backlog 确认丢弃。
            crate::channels::telegram::TelegramAdapter::new(token.clone(), resume_pending),
        )),
        #[cfg(feature = "feishu")]
        crate::channels::PlatformConfig::Feishu { app_id, app_secret } => Ok(Arc::new(
            crate::channels::feishu::FeishuAdapter::new(app_id.clone(), app_secret.clone()),
        )),
        // Config may name a platform this binary was built without — the
        // feature and the platform share one name, so `{0}` serves both.
        #[allow(unreachable_patterns)]
        _ => Err(crate::channels::ChannelError::Config(format!(
            "platform '{}' is not compiled in this build (kernel feature `{0}`)",
            platform.name()
        ))),
    }
}

#[cfg(test)]
#[path = "hub_test.rs"]
mod tests;
