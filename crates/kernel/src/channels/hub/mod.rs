use crate::event::{Event, ModelEvent};
use crate::kernel::Kernel;

use crate::types::{ContentBlock, Result, SessionId};
use dashmap::DashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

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

mod instance;
mod reconcile;
pub(crate) use instance::ChannelInstance;
#[cfg(test)]
pub(crate) use instance::LiveChannelConfig;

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

/// 测试接缝：替代 `make_adapter` 的工厂——reconcile 的重建探活
/// 需要就绪信号可控的 mock（真 adapter 的 `await_ready` 依赖真实网络）。
/// 第二个参数是 `resume_pending`（蓝绿重建的接班 receiver 续传在途
/// 消息，见 `ChannelHub::make_adapter`）——测试可断言 rebuild/start 的传值。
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

/// Manages the lifecycle of all platform channels and routes incoming
/// messages to the kernel.
pub struct ChannelHub {
    store: Arc<dyn ChannelStore>,
    pub(crate) instances: Arc<DashMap<String, ChannelInstance>>,
    obs: Arc<ObsTracker>,
    ask: Arc<AskCardRegistry>,
    /// Live inbound event stream for opted-in WS subscribers (no replay).
    pub(crate) event_tx: tokio::sync::broadcast::Sender<crate::channels::ChannelWireEvent>,
    /// Shared with adapters so raw JSON is cloned only when raw WS
    /// subscribers exist.
    raw_event_subscribers: crate::channels::RawEventCounter,
    /// 各飞书逻辑通道实例的去重表弱引用索引。
    #[cfg(feature = "feishu")]
    feishu_dedups: std::sync::Mutex<
        std::collections::HashMap<String, std::sync::Weak<crate::channels::feishu::FeishuDedup>>,
    >,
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
            event_tx: tokio::sync::broadcast::channel(1024).0,
            raw_event_subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(feature = "feishu")]
            feishu_dedups: std::sync::Mutex::new(std::collections::HashMap::new()),
            #[cfg(test)]
            adapter_factory: std::sync::Mutex::new(None),
        }
    }

    /// Subscribe to the live inbound channel event stream (real-time only).
    pub(crate) fn subscribe_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::channels::ChannelWireEvent> {
        self.event_tx.subscribe()
    }

    /// Shared raw-subscriber counter handed to adapters on creation.
    pub(crate) fn raw_event_subscribers(&self) -> crate::channels::RawEventCounter {
        Arc::clone(&self.raw_event_subscribers)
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
                    entry.config.as_ref().clone(),
                    Arc::clone(&entry.adapter),
                ))
            }
            None => {
                let matches: Vec<_> = self
                    .instances
                    .iter()
                    .filter(|e| e.config.platform.name_is(platform))
                    .map(|e| {
                        (
                            e.key().clone(),
                            e.config.as_ref().clone(),
                            Arc::clone(&e.adapter),
                        )
                    })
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
    /// mock——真 adapter 的 `await_ready` 依赖真实网络），生产走
    /// [`Self::build_adapter`]。
    #[allow(clippy::unused_self)] // 测试分支要读浅拷贝的 `adapter_factory`
    fn make_adapter(
        &self,
        name: &str,
        platform: &crate::channels::PlatformConfig,
        resume_pending: bool,
    ) -> std::result::Result<Arc<dyn PlatformAdapter>, crate::channels::ChannelError> {
        #[cfg(test)]
        if let Some(factory) = self.adapter_factory.lock().unwrap().clone() {
            return factory(platform, resume_pending);
        }
        self.build_adapter(name, platform, resume_pending)
    }

    #[allow(clippy::unused_self)] // 非 feishu 构建不读实例去重表
    fn build_adapter(
        &self,
        name: &str,
        platform: &crate::channels::PlatformConfig,
        resume_pending: bool,
    ) -> std::result::Result<Arc<dyn PlatformAdapter>, crate::channels::ChannelError> {
        #[cfg(not(feature = "feishu"))]
        let _ = name;
        #[cfg(not(feature = "telegram"))]
        let _ = resume_pending;
        match platform {
            #[cfg(feature = "telegram")]
            crate::channels::PlatformConfig::Telegram { token } => Ok(Arc::new(
                // 蓝绿重建的接班 receiver 续传在途消息（服务端确认位点即
                // 旧实例处理位点），不能像冷启动那样 skip_backlog 确认丢弃。
                crate::channels::telegram::TelegramAdapter::new(token.clone(), resume_pending),
            )),
            #[cfg(feature = "feishu")]
            crate::channels::PlatformConfig::Feishu { app_id, app_secret } => {
                let adapter: Arc<dyn PlatformAdapter> =
                    self.build_feishu_adapter(name, app_id, app_secret);
                Ok(adapter)
            }
            #[cfg(feature = "weixin")]
            crate::channels::PlatformConfig::Weixin {
                bot_token,
                base_url,
                ..
            } => Ok(Arc::new(crate::channels::weixin::WeixinAdapter::new(
                bot_token.clone(),
                base_url.as_deref(),
            )?)),
            // Config may name a platform this binary was built without — the
            // feature and the platform share one name, so `{0}` serves both.
            #[allow(unreachable_patterns)]
            _ => Err(crate::channels::ChannelError::Config(format!(
                "platform '{}' is not compiled in this build (kernel feature `{0}`)",
                platform.name()
            ))),
        }
    }

    #[cfg(feature = "feishu")]
    fn build_feishu_adapter(
        &self,
        name: &str,
        app_id: &str,
        app_secret: &str,
    ) -> Arc<crate::channels::feishu::FeishuAdapter> {
        Arc::new(
            crate::channels::feishu::FeishuAdapter::new(app_id.to_string(), app_secret.to_string())
                .with_dedup(self.shared_feishu_dedup(name)),
        )
    }

    #[cfg(feature = "feishu")]
    fn shared_feishu_dedup(&self, name: &str) -> Arc<crate::channels::feishu::FeishuDedup> {
        let mut tables = self.feishu_dedups.lock().unwrap();
        // 回收无存活实例的弱引用，索引规模随存活通道有界。
        tables.retain(|_, weak| weak.strong_count() > 0);
        if let Some(dedup) = tables.get(name).and_then(std::sync::Weak::upgrade) {
            return dedup;
        }
        let dedup = Arc::new(crate::channels::feishu::FeishuDedup::new());
        tables.insert(name.to_string(), Arc::downgrade(&dedup));
        dedup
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

#[cfg(test)]
#[path = "hub_test.rs"]
mod tests;
