use crate::event::{AgentEvent, AgentStatus, Envelope, Event, InternalEvent};
use crate::kernel::Kernel;
use crate::transport::{recv_frame_payload, send_frame};
use crate::types::{Result, Role};
use crate::wire::{decode_inbound, unsupported_method_error, InboundFrame, RespBody, WireMsg};
use futures::FutureExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
mod channel_subscription;
mod dispatcher;
mod event_buffer;
use event_buffer::{EventBuffer, SessionSubscribers};

/// 连接保活间隔：服务端 writer 侧独立发 `Ping`。
///
/// 读循环是同步 dispatch 的（一个请求处理完才读下一帧），所以长 RPC
/// ——`Reload` 的频道探活/停等、扩展包安装的 clone——期间它既读不到
/// 客户端的 `Ping`，也回不了 `Pong`。保活因此不能挂在读循环上：writer
/// 是独立任务，照样能把心跳发出去，客户端据此知道对端没死。间隔必须
/// 小于客户端的心跳超时（`client::remote` 的 `HEARTBEAT_TIMEOUT_SECS`，
/// 那边有编译期断言）。
pub(crate) const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);

fn should_clear_event_buffer(event: &Event) -> bool {
    matches!(
        event,
        Event::Internal(InternalEvent::MessageAdded { message })
            if matches!(message.role, Role::System | Role::User | Role::Assistant)
    )
}

/// Handle one envelope from the kernel event bus: buffer it for replay and
/// fan it out to real-time wire subscribers.
///
/// `Event::Internal` is never put on the wire: those events are for
/// in-process consumers (e.g. Conductor persistence) only. In particular,
/// `InternalEvent::MessageReplaced` carries the full message history, which
/// can exceed the wire frame limit and kill the connection — and every
/// subsequent replay on re-subscribe. Wire clients learn about replaced
/// history via the lightweight `AgentEvent::MessageReplaced` re-published by
/// the conductor and reload messages on demand.
fn forward_envelope(
    sid: &crate::types::SessionId,
    envelope: &Envelope,
    event_buffer: &EventBuffer,
    session_subscribers: &SessionSubscribers,
    all_subscribers: &broadcast::Sender<Envelope>,
) {
    if should_clear_event_buffer(&envelope.event) {
        event_buffer.clear(sid);
        return;
    }
    if matches!(envelope.event, Event::Internal(_)) {
        return;
    }

    // 旁问事件只发实时订阅、不进回放缓冲：它们是瞬态的（重放只会把
    // 过期 delta 重新灌给刚订阅的客户端），且 btw 永远不会触发缓冲
    // 清空（不产 MessageAdded），放进去只会白白挤占 10k 上限。
    if !matches!(envelope.event, Event::Btw(_)) {
        event_buffer.push(envelope.clone());
    }

    if matches!(
        &envelope.event,
        Event::Agent(AgentEvent::Lifecycle {
            state: AgentStatus::Stopped { .. }
        })
    ) {
        event_buffer.remove(sid);
    }

    session_subscribers.publish(sid, envelope);
    // Cross-session live stream (SubscribeAll); lagging receivers just
    // lose events — a global feed must never block the forwarder.
    let _ = all_subscribers.send(envelope.clone());
}

/// Short human-readable summary for error logs — avoids dumping full payloads.
fn wire_msg_summary(msg: &WireMsg) -> String {
    match msg {
        WireMsg::Request { id, .. } => format!("request id={id}"),
        WireMsg::Response { id, .. } => format!("response id={id}"),
        WireMsg::Event(envelope) => format!(
            "event session_id={} event_id={}",
            envelope.session_id, envelope.event_id
        ),
        WireMsg::Noti(_) => "notification".to_owned(),
        WireMsg::ChannelEvent(ev) => format!("channel_event channel={}", ev.channel),
        WireMsg::Ping => "ping".to_owned(),
        WireMsg::Pong => "pong".to_owned(),
    }
}

/// Kernel daemon server. Bridges external connections to the local Kernel.
#[derive(Clone)]
pub struct KernelServer {
    pub(crate) kernel: Arc<Kernel>,
    pub(crate) restart_tx: Option<mpsc::Sender<()>>,
    pub(crate) instance_id: Arc<str>,
    pub(crate) connections: Arc<dashmap::DashMap<u64, tokio_util::sync::CancellationToken>>,
    pub(crate) next_conn_id: Arc<std::sync::atomic::AtomicU64>,
    /// Cron scheduler.  Held here because the `KernelServer` owns the lifecycle
    /// of the cron subsystem (start / reload / shutdown) independently of the
    /// `Kernel`, which only provides the data layer (`CronStore`).
    pub(crate) cron_scheduler: Arc<std::sync::Mutex<Option<Arc<crate::cron::CronScheduler>>>>,
    /// Cron 回执 watcher 的任务句柄：优雅停机 cancel 后要等它把已入队
    /// 的回执排空（有预算兜底）——停机打断的批次正是 `last_error`
    /// 的标称场景，随进程退出丢掉就等于特性没做。
    pub(crate) receipt_watcher: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    pub(crate) shutdown: tokio_util::sync::CancellationToken,
    /// Per-session event buffer for replay on re-subscribe.
    pub(crate) event_buffer: Arc<EventBuffer>,
    /// Real-time event subscribers per session.
    pub(crate) session_subscribers: Arc<SessionSubscribers>,
    /// Cross-session live event stream (real-time only, no replay).
    pub(crate) all_subscribers: broadcast::Sender<Envelope>,
}

impl KernelServer {
    /// Create a server without lifecycle restart support.
    pub fn new(kernel: Arc<Kernel>) -> Self {
        Self::with_lifecycle(kernel, None)
    }

    /// Create a server with an optional restart request sink.
    pub fn with_lifecycle(kernel: Arc<Kernel>, restart_tx: Option<mpsc::Sender<()>>) -> Self {
        // Adopt the kernel's slot so the RPC dispatcher and agents (cron
        // tool) notify the same scheduler instance.
        let cron_scheduler = kernel.cron_scheduler_slot();
        kernel
            .restart_slot()
            .lock()
            .unwrap()
            .clone_from(&restart_tx);
        Self {
            kernel,
            restart_tx,
            instance_id: Arc::from(ulid::Ulid::new().to_string()),
            connections: Arc::new(dashmap::DashMap::new()),
            next_conn_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            cron_scheduler,
            receipt_watcher: Arc::new(std::sync::Mutex::new(None)),
            shutdown: tokio_util::sync::CancellationToken::new(),
            event_buffer: Arc::new(EventBuffer::new(10_000)),
            session_subscribers: Arc::new(SessionSubscribers::new(4096)),
            all_subscribers: broadcast::channel(4096).0,
        }
    }

    pub async fn start(&self, config: &crate::config::Config) {
        self.kernel.start();

        if let Some(store) = self.kernel.cron_store.as_ref() {
            let (task_tx, task_rx) = mpsc::channel(64);
            let scheduler = Arc::new(crate::cron::CronScheduler::new(Arc::clone(store), task_tx));

            let sched_clone = Arc::clone(&scheduler);
            // cron 触发挂 intake 闸：关停第一步即停止新触发；worker 同
            // 挂 intake（下方 worker_token），①后不再从队列取新任务。
            let cron_token = self.kernel.intake_token().child_token();
            tokio::spawn(async move { sched_clone.run(cron_token).await });

            let worker = crate::cron::CronWorker::new(
                Arc::clone(&self.kernel) as Arc<dyn crate::cron::CronExecutor>,
                task_rx,
                Arc::clone(store),
                Some(Arc::clone(&scheduler)),
                self.kernel.data_dir().await,
            );
            // worker 也挂 intake 闸（S4）：①后不再从队列取新任务——
            // 否则 SendMessage 类任务 publish 即按成功记账但 run 已被
            // 闸挡（假成功），Shell 类在 teardown 期间真实执行。
            let worker_token = self.kernel.intake_token().child_token();
            tokio::spawn(async move { worker.run(worker_token).await });

            *self.cron_scheduler.lock().unwrap() = Some(scheduler);

            self.start_cron_receipt_watcher(self.shutdown.child_token());
        }

        if let Some(ref mgr) = self.kernel.channel_manager {
            let weak = Arc::downgrade(&self.kernel);
            if let Err(e) = mgr
                .start_all(
                    self.kernel.intake_token(),
                    self.shutdown.clone(),
                    config.channels.clone(),
                    weak,
                )
                .await
            {
                tracing::warn!(error = %e, "some channels failed to start");
            }
        }

        // Start the global event-forwarder task that assigns event IDs,
        // buffers events, and forwards them to real-time subscribers.
        self.start_event_forwarder(self.shutdown.child_token());
        self.start_subscriber_sweeper(self.shutdown.child_token());
    }

    fn start_event_forwarder(&self, cancel: tokio_util::sync::CancellationToken) {
        let event_buffer = Arc::clone(&self.event_buffer);
        let session_subscribers = Arc::clone(&self.session_subscribers);
        let all_subscribers = self.all_subscribers.clone();
        let bus = match self.kernel.event_bus() {
            Some(b) => b,
            None => return,
        };

        tokio::spawn(async move {
            let mut subscriber = bus.subscribe_all();
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    Some((sid, envelope)) = subscriber.recv() => {
                        forward_envelope(&sid, &envelope, &event_buffer, &session_subscribers, &all_subscribers);
                    }
                }
            }
            tracing::info!("event forwarder exited");
        });
    }

    /// cron `SendMessage` 的异步回执：入队只计次（开跑前已清旧错），turn 的
    /// 真实终态异步到达——盯事件总线上带来源标记（[`crate::types::InputOrigin`]）
    /// 的 `AgentStatus::Stopped`，按 job 身份对账：失败类终态写回该 job 的
    /// `last_error`、完成按跑满规则清错或恢复、用户取消不动。别的来源的 turn
    /// （用户消息等）结构性不可达本路径。同一 job 多轮并发时回执按到达先后
    /// 生效、后到覆盖先到（不做轮次序号对账）。
    /// 已知留白：排队中被撤回（mailbox remove/clear/steer 提升）的
    /// cron 消息不产生终态事件，该 job 的 `last_error` 滞留到下一次
    /// 运行——撤回是显式人工干预，可接受。
    fn start_cron_receipt_watcher(&self, cancel: tokio_util::sync::CancellationToken) {
        let Some(store) = self.kernel.cron_store.clone() else {
            return;
        };
        let Some(bus) = self.kernel.event_bus() else {
            return;
        };
        // 过滤在入队前生效（clone 之前）：只有 turn 终态进这个队列，
        // streaming 事件风暴灌不满它、也更不会把它要等的那条挤掉。
        let mut subscriber = bus.subscribe_all_filtered(|envelope| {
            matches!(
                envelope.event,
                crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                    state: crate::event::AgentStatus::Stopped { .. },
                })
            )
        });
        let handle = tokio::spawn(async move {
            // cancel 触发后转入排空模式（硬预算兜底防悬挂）：把已入队
            // 未处理的回执处理完再退——优雅停机打断的批次（kernel.stop
            // 阶段②发出的 Stopped）正是 last_error 的标称场景。
            let mut drain_deadline: Option<tokio::time::Instant> = None;
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled(), if drain_deadline.is_none() => {
                        drain_deadline =
                            Some(tokio::time::Instant::now() + Duration::from_secs(2));
                    }
                    () = tokio::time::sleep_until(drain_deadline.unwrap_or_else(
                        // 仅排空模式生效（guard 保证）；占位值只为惰性求值。
                        || tokio::time::Instant::now() + Duration::from_hours(1),
                    )), if drain_deadline.is_some() => break,
                    maybe = subscriber.recv() => {
                        let Some((_, envelope)) = maybe else {
                            break;
                        };
                        let crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                            state:
                                crate::event::AgentStatus::Stopped {
                                    reason,
                                    origin:
                                        Some(crate::types::InputOrigin::Cron { job_id }),
                                },
                        }) = &envelope.event
                        else {
                            continue;
                        };
                        let job_id = job_id.clone();
                        // 单条处理 panic 不拖垮 watcher：无人监管的常驻
                        // 任务静默死掉 = 回执停消费且毫无信号。
                        let handled = std::panic::AssertUnwindSafe(async {
                            match crate::cron::receipt_outcome(reason) {
                                crate::cron::ReceiptOutcome::Error(error) => {
                                    tracing::warn!(
                                        job = %job_id.0,
                                        "cron async failure: {error}"
                                    );
                                    if let Err(e) = store.set_last_error(&job_id, Some(error)).await {
                                        tracing::error!("failed to write cron last_error: {e}");
                                    }
                                }
                                crate::cron::ReceiptOutcome::Clear => {
                                    if let Err(e) = store.set_last_error(&job_id, None).await {
                                        tracing::error!("failed to clear cron last_error: {e}");
                                    }
                                }
                                crate::cron::ReceiptOutcome::Ignore => {}
                            }
                        })
                        .catch_unwind()
                        .await;
                        if handled.is_err() {
                            tracing::error!("cron receipt watcher: handler panicked; continuing");
                        }
                    }
                }
            }
            tracing::info!("cron receipt watcher exited");
        });
        *self.receipt_watcher.lock().unwrap() = Some(handle);
    }

    fn start_subscriber_sweeper(&self, cancel: tokio_util::sync::CancellationToken) {
        let session_subscribers = Arc::clone(&self.session_subscribers);

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_mins(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => session_subscribers.prune_idle(),
                }
            }

            tracing::info!("event subscriber sweeper exited");
        });
    }

    /// Run the server on already-bound listeners.
    ///
    /// Returns after either `shutdown` or the server's internal token is
    /// cancelled. All background tasks and the kernel are stopped before
    /// returning, so callers only need to wait for connections to drain.
    pub async fn serve(
        &self,
        listeners: Vec<crate::transport::Listener>,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        // One accept task per listener; every connection lands in the
        // same handler regardless of which door it came through.
        for listener in listeners {
            let server = Arc::new(self.clone());
            let cancel = self.shutdown.child_token();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => break,
                        result = listener.accept() => {
                            let (stream, _) = match result {
                                Ok(pair) => pair,
                                Err(e) => {
                                    tracing::warn!("Accept error: {e}");
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                    continue;
                                }
                            };
                            server.spawn_connection(stream);
                        }
                    }
                }
            });
        }
        // hooks/daemon_up/：此刻 listeners 已绑、后台服务已起——"up 之后"
        // 触发点。后台任务里跑，daemon 不等（不挡 accept）；脚本可立即回连
        // CLI（socket 已在服务）。JoinHandle 留到关停路径：若关停时 up 链
        // 仍在跑，先等它收尾再跑 down 链（保证 down 在 up 之后的时序）。
        // 关停已在 pending（boot 窗口内 stop）：跳过 up，直接进关停流程，
        // 不白等 N×30s。
        let up_task = if self.shutdown.is_cancelled() || shutdown.is_cancelled() {
            None
        } else {
            Some(tokio::spawn({
                let data_dir = self.kernel.data_dir().await;
                async move {
                    crate::hook::run_daemon_point(&data_dir, crate::hook::POINT_DAEMON_UP).await;
                }
            }))
        };
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => {},
            () = shutdown.cancelled() => {},
        }
        tracing::info!("Server shutting down, accept loops stopped");
        // hooks/daemon_down/：关停清理（关停信号已到、kernel 拆除前——此时
        // socket 仍在服务，脚本可回连 CLI），等它跑完再拆：运行时退出会
        // 回收子进程，不等则清理不可靠。每条脚本 30s 硬顶兜底（引擎超时
        // 按组杀）。先等可能仍在飞的 up 链，避免 down/up 并发（示例对
        // ollama 的 pkill 不得先于 nohup 落地）。
        if let Some(up_task) = up_task {
            let _ = up_task.await;
        }
        crate::hook::run_daemon_point(
            &self.kernel.data_dir().await,
            crate::hook::POINT_DAEMON_DOWN,
        )
        .await;
        // Idempotent: stops the kernel (停 run + 终态投递 + 持久化排空)
        // then cancels all connections/background tasks, regardless of
        // which token ended the wait.
        self.shutdown().await;
        Ok(())
    }

    /// Track and serve one accepted connection.
    fn spawn_connection(self: &Arc<Self>, stream: crate::transport::Stream) {
        let conn_id = self
            .next_conn_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let server = Arc::clone(self);
        let connections = Arc::clone(&self.connections);
        let cancel = self.shutdown.child_token();
        connections.insert(conn_id, cancel.clone());
        tokio::spawn(async move {
            if let Err(e) = server.handle_connection(stream, cancel).await {
                tracing::warn!("Connection {conn_id} error: {e}");
            }
            connections.remove(&conn_id);
            tracing::debug!("Connection {conn_id} closed");
        });
    }

    pub async fn shutdown(&self) {
        // 先停内核（①关 intake 入口 → ②停 run + 终态投递 grace +
        // 持久化排空），再 cancel server 自身 token——通道 forwarder /
        // wire event forwarder / cron worker / 连接都挂在这个 token
        // 上，它们必须活到 kernel.stop() 返回，否则终态事件
        // （Stopped → 状态卡 PATCH / 客户端通知）无人投递。
        self.kernel.stop().await;
        self.shutdown.cancel();
        // cancel 后回执 watcher 转入排空模式；等它排完再返回，否则
        // 进程随即退出，队列尾部的停机回执丢失。
        let watcher = self.receipt_watcher.lock().unwrap().take();
        if let Some(watcher) = watcher {
            let _ = watcher.await;
        }
    }

    /// 防御性强拆（宿主进程等不到 serve 退出、准备 abort serve 任务
    /// 时用）：只发信号不等待——kernel 与 server 的全部生命周期 token
    /// 取消，旧 daemon 的通道/conductor/cron 必死；abort 只放弃等
    /// 待，不放任旧内核与新内核并存（S2）。
    pub async fn force_shutdown(&self) {
        self.kernel.close_tokens();
        self.shutdown.cancel();
        // force 路径不跑 Kernel::stop()，但锁必须在此释放：新 daemon
        // 等不到旧 kernel 的全部 Arc 掉落（连接任务、cron worker 都
        // 持有克隆）——不释放则随后的重启必然撞自己的锁。
        self.kernel.release_daemon_guard();
    }

    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }

    async fn handle_connection(
        self: Arc<Self>,
        stream: crate::transport::Stream,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        const OUTBOUND_CHANNEL_SIZE: usize = 4096;

        // 连接的扩展身份：ext_* 方法的归属键，断开时 RAII 回收的边界。
        let conn_id = format!("conn_{}", ulid::Ulid::new().to_string().to_lowercase());

        let (mut read_half, mut write_half) = stream.into_split();
        let (send_tx, mut send_rx) = mpsc::channel::<WireMsg>(OUTBOUND_CHANNEL_SIZE);

        let cancel_writer = cancel.clone();
        let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let writer = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = cancel_writer.cancelled() => break,
                    _ = keepalive.tick() => {
                        // 保活读循环阻塞期间也要发得出去（见 KEEPALIVE_INTERVAL）。
                        if let Err(e) = send_frame(&mut write_half, &WireMsg::Ping).await {
                            tracing::warn!("Keepalive send failed, closing connection: {e}");
                            break;
                        }
                    }
                    maybe_msg = send_rx.recv() => {
                        match maybe_msg {
                            Some(msg) => {
                                if let Err(e) = send_frame(&mut write_half, &msg).await {
                                    if e.kind() == std::io::ErrorKind::InvalidData {
                                        // Our own frame exceeded MAX_FRAME_SIZE or
                                        // failed to serialize: a payload bug on our
                                        // side, not a network issue. Log loudly —
                                        // a silent drop here is how an oversized
                                        // event kills connections unnoticed.
                                        tracing::error!(
                                            "Outbound frame rejected ({}): {e}",
                                            wire_msg_summary(&msg)
                                        );
                                    } else {
                                        tracing::warn!(
                                            "Send frame error, closing connection: {e}"
                                        );
                                    }
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                }
            }
        });

        let notification_cancel = cancel.clone();
        let notification_send_tx = send_tx.clone();
        let bus = self.kernel.notification_bus();
        let mut rx = bus.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = notification_cancel.cancelled() => break,
                    res = rx.recv() => {
                        match res {
                            Ok(noti) => {
                                if let Err(e) = notification_send_tx.try_send(WireMsg::Noti(noti)) {
                                    match e {
                                        mpsc::error::TrySendError::Full(_) => {
                                            tracing::warn!("Outbound channel full, dropping notification");
                                        }
                                        mpsc::error::TrySendError::Closed(_) => break,
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(n)) => {
                                tracing::warn!("Notification subscriber lagged, dropped {n} messages");
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });

        let subscriptions: std::sync::Arc<
            tokio::sync::RwLock<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>,
        > = std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));

        let mut consecutive_bad_frames: u32 = 0;
        loop {
            let payload = tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                result = recv_frame_payload(&mut read_half) => match result {
                    Ok(p) => p,
                    Err(e) => {
                        match e.kind() {
                            // Peer closed the connection without a protocol-level
                            // goodbye — a routine client disconnect, not an error.
                            std::io::ErrorKind::UnexpectedEof => {
                                tracing::debug!("Client disconnected: {e}");
                            }
                            // Oversized frame: the payload was left unread,
                            // the stream is desynchronized — unsalvageable.
                            std::io::ErrorKind::InvalidData => {
                                tracing::warn!("Inbound frame rejected: {e}");
                            }
                            _ => {
                                tracing::warn!("Recv frame error, closing connection: {e}");
                            }
                        }
                        break;
                    }
                },
            };

            // Frame-level version tolerance: a payload from a newer peer
            // that fails to decode must not kill the connection — answer
            // salvaged requests with a per-call error, skip the rest.
            let msg = match decode_inbound(&payload) {
                InboundFrame::Msg(m) => {
                    consecutive_bad_frames = 0;
                    *m
                }
                InboundFrame::Undecodable {
                    request_id,
                    method_hint,
                    error,
                } => {
                    consecutive_bad_frames += 1;
                    if consecutive_bad_frames > crate::wire::MAX_CONSECUTIVE_UNDECODABLE_FRAMES {
                        tracing::error!("Too many undecodable frames in a row, closing connection");
                        break;
                    }
                    match request_id {
                        Some(id) => {
                            tracing::warn!(
                                "Undecodable request (method hint {method_hint:?}), \
                                 replying unsupported_method: {error}"
                            );
                            let body = RespBody::Err {
                                error: unsupported_method_error(method_hint.as_deref(), &error),
                            };
                            if let Err(e) = send_tx.send(WireMsg::Response { id, body }).await {
                                tracing::warn!(
                                    "Outbound channel closed, dropping response for id={id}: {e}"
                                );
                                break;
                            }
                        }
                        None => {
                            tracing::warn!("Inbound frame undecodable, skipping: {error}");
                        }
                    }
                    continue;
                }
            };

            match msg {
                WireMsg::Ping => {
                    if let Err(e) = send_tx.try_send(WireMsg::Pong) {
                        match e {
                            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                                tracing::warn!("Outbound channel full, dropping pong");
                            }
                            tokio::sync::mpsc::error::TrySendError::Closed(_) => break,
                        }
                    }
                }
                WireMsg::Request { id, method } => {
                    let body = self
                        .dispatch_request(
                            std::sync::Arc::clone(&subscriptions),
                            send_tx.clone(),
                            cancel.clone(),
                            &conn_id,
                            method,
                        )
                        .await;
                    if let Err(e) = send_tx.send(WireMsg::Response { id, body }).await {
                        tracing::warn!(
                            "Outbound channel closed, dropping response for id={id}: {e}"
                        );
                        break;
                    }
                }
                WireMsg::Event { .. }
                | WireMsg::Response { .. }
                | WireMsg::Noti { .. }
                | WireMsg::ChannelEvent { .. } => {
                    tracing::warn!("Unexpected message from client: {:?}", msg);
                }
                WireMsg::Pong => {}
            }
        }

        let subs = subscriptions.write().await;
        for (_, handle) in subs.iter() {
            handle.abort();
        }
        drop(subs);

        cancel.cancel();
        let _ = writer.await;

        Ok(())
    }
}

#[cfg(test)]
mod event_buffer_test;
#[cfg(test)]
mod mod_test;
