//! Message → session routing: mention rules, thread rules, mapping keys,
//! session creation, and model-key resolution.

use crate::kernel::{CreateSessionInput, Kernel};
use crate::storage::SessionStore;
use crate::types::{Result, SessionId};

use std::sync::Arc;
use tracing::{debug, info, warn};

use crate::channels::{
    ChannelConfig, ChannelMessage, ChannelStore, HistoryContainer, PlatformAdapter, PlatformConfig,
};

#[cfg(test)]
#[path = "routing_test.rs"]
mod tests;

/// Why a `/thread` command cannot open a thread off this message (its
/// refusal text), if it can't. Telegram has no threads at all — the
/// message-id-keyed session would be an orphan there; without the
/// message id there is nothing to anchor and key by, and the chat-level
/// session must never be hijacked. Also gates the history-cursor
/// advance: a refused command ran nothing and settles no prior context.
pub(crate) fn thread_refusal(config: &ChannelConfig, msg: &ChannelMessage) -> Option<&'static str> {
    // Already in a thread: the command's promise can't be kept —
    // refuse rather than silently run a plain trigger (or worse, fork
    // a parallel session into the same visible thread).
    if msg.thread_id.is_some() {
        return Some("Already in a thread — just send your message directly.");
    }
    if !matches!(config.platform, PlatformConfig::Feishu { .. }) {
        return Some("This platform does not support threads.");
    }
    if msg.external_message_id.is_none() {
        return Some("Cannot open a thread off this message.");
    }
    None
}

/// The history container for a triggering message: its thread when sent
/// inside one, otherwise the chat itself.
pub(crate) fn history_container(msg: &ChannelMessage) -> HistoryContainer {
    match &msg.thread_id {
        Some(tid) => HistoryContainer::Thread(tid.clone()),
        None => HistoryContainer::Chat(msg.external_chat_id.clone()),
    }
}

/// Where a message's effective mention requirement comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MentionSource {
    ThreadOverride,
    ChatOverride,
    Default,
}

impl std::fmt::Display for MentionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::ThreadOverride => "thread override",
            Self::ChatOverride => "chat override",
            Self::Default => "channel default",
        };
        f.write_str(label)
    }
}

/// Read one container's mention override; a store error falls back to
/// no override (i.e. the configured behavior) with a warning rather than
/// silently flipping the gate.
pub(crate) async fn read_mention_override(
    store: &Arc<dyn ChannelStore>,
    channel_name: &str,
    container_id: &str,
) -> Option<bool> {
    match store.get_mention_override(channel_name, container_id).await {
        Ok(value) => value,
        Err(e) => {
            warn!(error = %e, "mention override read failed, falling back to default");
            None
        }
    }
}

/// The mention requirement applying to a message: the container's own
/// override (thread when inside one, else the chat), then — for threads —
/// the chat's override, then the channel config. DMs never consult the
/// store (the adapter marks them all as mentions anyway).
pub(crate) async fn resolve_require_mention(
    store: &Arc<dyn ChannelStore>,
    config: &ChannelConfig,
    msg: &ChannelMessage,
) -> (bool, MentionSource) {
    if !msg.is_group {
        return (config.require_mention, MentionSource::Default);
    }
    let container = history_container(msg);
    let own = read_mention_override(store, &config.name, container.id()).await;
    if let Some(value) = own {
        let source = if matches!(container, HistoryContainer::Thread(_)) {
            MentionSource::ThreadOverride
        } else {
            MentionSource::ChatOverride
        };
        return (value, source);
    }
    if matches!(container, HistoryContainer::Thread(_)) {
        let chat = read_mention_override(store, &config.name, &msg.external_chat_id).await;
        if let Some(value) = chat {
            return (value, MentionSource::ChatOverride);
        }
    }
    (config.require_mention, MentionSource::Default)
}

/// The effective `reply_in_thread` for one incoming message: the
/// per-chat override (`/threads on|off`) wins over the default. The
/// default is the channel config in group chats; **private chats
/// default to off even when the config is on** — threading a DM adds
/// nothing by default, and a per-chat override is how a DM opts in.
pub(crate) async fn resolve_reply_in_thread(
    store: &Arc<dyn ChannelStore>,
    config: &ChannelConfig,
    msg: &ChannelMessage,
) -> bool {
    let default = config.reply_in_thread && msg.is_group;
    match store
        .get_rit_override(&config.name, &msg.external_chat_id)
        .await
    {
        Ok(value) => value.unwrap_or(default),
        Err(e) => {
            warn!(error = %e, "rit override read failed, falling back to channel config");
            default
        }
    }
}

/// The jump link for one `/sessions` entry and whether it points into a
/// thread: anchored at the session's latest routed message (in-thread
/// when the session lives in a thread), falling back to the root message
/// the session keys by, then to a plain chat link. `None` for doc-comment
/// sessions (no chat target) or unsupported platforms.
pub(crate) async fn session_jump_link(
    store: &Arc<dyn ChannelStore>,
    adapter: &Arc<dyn PlatformAdapter>,
    sid: &SessionId,
) -> Option<(String, bool)> {
    let routing = store.find_routing_by_session(sid).await.ok()??;
    if routing.doc_comment.is_some() {
        return None;
    }
    if let Some(target) = routing.reply_msg_id.as_deref().or_else(|| {
        routing
            .mapping_key
            .starts_with("om_")
            .then_some(routing.mapping_key.as_str())
    }) {
        if let Some(link) = adapter.thread_link(&routing.external_chat_id, target).await {
            return Some((link, true));
        }
    }
    adapter
        .chat_link(&routing.external_chat_id)
        .await
        .map(|link| (link, false))
}

/// Compute the message ID a reply should be anchored to.
///
/// Replies to in-thread messages always stay in that thread. When the
/// channel's `reply_in_thread` is enabled, group messages additionally anchor
/// to the triggering message so the reply opens/continues its thread
/// (Feishu thread reply, Telegram quote-reply). Private chats anchor only
/// when their effective `reply_in_thread` is on (off by default there, see
/// [`resolve_reply_in_thread`]) — DM threading is an explicit per-chat opt-in.
pub(crate) fn reply_anchor(msg: &ChannelMessage, reply_in_thread: bool) -> Option<String> {
    msg.external_message_id
        .clone()
        .filter(|_| msg.thread_id.is_some() || reply_in_thread)
}

/// The reply anchor for a command's feedback. At chat level (a
/// top-level group message in `reply_in_thread` mode) only
/// conversation-opening triggers anchor — their reply opens the
/// thread. All other command feedback (info, admin, usage errors)
/// addresses the chat as a whole and stays in the main flow,
/// unanchored. Everywhere else the regular [`reply_anchor`] rules
/// apply.
pub(crate) fn command_reply_anchor(
    msg: &ChannelMessage,
    reply_in_thread: bool,
    cmd: &crate::channels::hub_command::ChannelCommand,
) -> Option<String> {
    if is_chat_level_message(msg, reply_in_thread)
        && !crate::channels::hub_command::opens_conversation(cmd)
    {
        None
    } else {
        reply_anchor(msg, reply_in_thread)
    }
}

/// Compute the session mapping key for an incoming message.
///
/// In `reply_in_thread` chats each conversation thread gets its own
/// session. (DMs only thread when their per-chat override turns it on —
/// see [`resolve_reply_in_thread`].) The bot's reply is what opens the
/// thread, so the thread's
/// *starting* message itself carries no `thread_id` — but every message
/// inside the thread carries one and replies to the thread's root message
/// (Feishu sets `root_id` to it). Keying in-thread messages by root id and
/// everything else by its own message id therefore keeps a whole thread in
/// one session while each new top-level message starts a fresh session.
///
/// A plain quote-reply (not in any thread) also carries `root_id` — it must
/// NOT join the quoted message's session: it starts its own, and the bot's
/// `reply_in_thread` answer opens a fresh thread anchored at it.
pub(crate) fn session_mapping_key(
    msg: &ChannelMessage,
    chat_id: &str,
    reply_in_thread: bool,
) -> String {
    // Doc-comment sessions key by the DOCUMENT — one session per document,
    // shared by all its comment threads — regardless of chat-oriented rules
    // (there is no chat). The per-trigger delivery target (which comment
    // thread the answer goes to) rides the mapping row, not this key.
    if let Some(dc) = &msg.doc_comment {
        return crate::channels::doc_comment_session_key(&dc.file_type, &dc.file_token);
    }
    // 空串按缺失处理：Some("") 若直接落键会产出空 mapping key，让所有空 thread_id
    // 调用方共用同一条映射行。
    let thread_id = msg.thread_id.as_deref().filter(|t| !t.is_empty());
    if reply_in_thread {
        if thread_id.is_some() {
            // Inside a thread: key by the thread's root message so the whole
            // thread shares one session (fall back to thread_id for older
            // event shapes without root_id).
            msg.root_id
                .as_deref()
                .filter(|r| !r.is_empty())
                .or(thread_id)
                .unwrap_or(chat_id)
                .to_string()
        } else {
            // Top-level trigger or plain quote-reply: a fresh session keyed
            // by the message itself.
            msg.external_message_id
                .as_deref()
                .filter(|m| !m.is_empty())
                .unwrap_or(chat_id)
                .to_string()
        }
    } else {
        thread_id.unwrap_or(chat_id).to_string()
    }
}

/// The session mapping key, reusing an existing thread mapping row across
/// `root_id` / `thread_id` payload shapes.
///
/// A thread's mapping row may be keyed by its root message id (`/thread`,
/// `reply_in_thread` with `root_id`) or by `thread_id` (events lacking
/// `root_id`). Returns the first existing mapping among the plain
/// [`session_mapping_key`] and payload aliases so a `root_id` appearing
/// later never forks the thread. Only when `root_id` is absent and no
/// alias row exists does it resolve the platform root (cached — see
/// [`PlatformAdapter::thread_root_id`]) to adopt an existing root-keyed
/// session. With no mapping under any candidate, returns the plain key
/// for creation; root lookup failure degrades to `thread_id` keying.
pub(crate) async fn effective_mapping_key(
    store: &Arc<dyn ChannelStore>,
    adapter: &Arc<dyn PlatformAdapter>,
    channel_name: &str,
    msg: &ChannelMessage,
    chat_id: &str,
    reply_in_thread: bool,
) -> Result<String> {
    let key = session_mapping_key(msg, chat_id, reply_in_thread);
    if msg.doc_comment.is_some() {
        return Ok(key);
    }
    let Some(thread_id) = msg.thread_id.as_deref().filter(|t| !t.is_empty()) else {
        return Ok(key);
    };
    // 先查载荷内已有键，零平台调用。
    let root_id = msg.root_id.as_deref().filter(|r| !r.is_empty());
    if let Some(hit) = find_first_mapping(
        store,
        channel_name,
        [key.as_str(), root_id.unwrap_or(""), thread_id],
    )
    .await?
    {
        if hit.0 != key {
            debug!(
                channel = %channel_name,
                thread_id,
                mapping_key = %hit.0,
                "thread resolves via alias mapping"
            );
        }
        return Ok(hit.0);
    }
    if root_id.is_some() {
        return Ok(key);
    }
    // 平台根解析：认领已有根键会话（如 /thread）。
    let resolved_root = adapter.thread_root_id(thread_id).await.unwrap_or_else(|e| {
        warn!(error = %e, "thread root lookup failed, using thread key");
        None
    });
    if let Some(r) = resolved_root.filter(|r| !r.is_empty() && r != &key) {
        if store.find_mapping(channel_name, &r).await?.is_some() {
            info!(
                channel = %channel_name,
                thread_id,
                root_id = %r,
                "thread resolves to the root message's session"
            );
            return Ok(r);
        }
    }
    Ok(key)
}

/// Whether a message is a top-level group message in `reply_in_thread`
/// mode (i.e. not inside any thread). Such messages address the chat as a
/// whole — e.g. a top-level `/model` switches every thread session, and a
/// top-level `/info` shows the chat-level session.
pub(crate) fn is_chat_level_message(msg: &ChannelMessage, reply_in_thread: bool) -> bool {
    reply_in_thread && msg.thread_id.is_none() && msg.root_id.is_none()
}

/// The session key a session-addressing command resolves at its
/// location: a chat-level message addresses the chat session,
/// anything else its conversation's key. (`reply_in_thread` keys
/// top-level messages by their own message id — a scope no follow-up
/// ever reaches — so resolving such commands by the plain mapping key
/// would always miss the session the user means.)
pub(crate) fn command_session_key<'a>(
    msg: &ChannelMessage,
    reply_in_thread: bool,
    chat_id: &'a str,
    mapping_key: &'a str,
) -> &'a str {
    if is_chat_level_message(msg, reply_in_thread) {
        chat_id
    } else {
        mapping_key
    }
}

/// First candidate (non-empty, deduped, in priority order) with an existing mapping row,
/// returning `(mapping_key, session_id)`.
pub(crate) async fn find_first_mapping<'a>(
    store: &Arc<dyn ChannelStore>,
    channel_name: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Result<Option<(String, SessionId)>> {
    let mut seen: Vec<&str> = Vec::new();
    for key in candidates {
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        if let Some(sid) = store.find_mapping(channel_name, key).await? {
            return Ok(Some((key.to_string(), sid)));
        }
    }
    Ok(None)
}

/// The subscription scope key for a `/subscribe`/`/unsubscribe` command:
/// the chat id at chat level (never the per-message `reply_in_thread`
/// key — subscriptions bind the conversation, not the command message's
/// own session), the thread's mapping key inside a thread. Inside a thread
/// it matches the session's `mapping_key` once a mapping row exists; if
/// `/subscribe` runs before any row and the first trigger lands on another
/// alias key, `scope_key` can still differ from `mapping_key`.
pub(crate) async fn subscription_scope_key(
    store: &Arc<dyn ChannelStore>,
    adapter: &Arc<dyn PlatformAdapter>,
    channel_name: &str,
    msg: &ChannelMessage,
    chat_id: &str,
    reply_in_thread: bool,
) -> Result<String> {
    if msg.thread_id.is_some() {
        effective_mapping_key(store, adapter, channel_name, msg, chat_id, reply_in_thread).await
    } else {
        Ok(chat_id.to_string())
    }
}

/// Get an existing session or create a new one, updating routing info.
/// The bool reports whether an existing mapping was reused — context-
/// injecting callers read it as "the thread's root is already consumed"
/// (thread mappings are conversation-only, see [`prepare_trigger`]).
/// `kind` is written on the create path only; reuse refreshes just the
/// reply anchor — kind flips (`/watch on|off`) go through the explicit
/// `update_mapping` path, so a racing dispatch can never flip a watched
/// row back to normal.
pub(crate) async fn get_or_create_session(
    channel_name: &str,
    store: &Arc<dyn ChannelStore>,
    kernel: &Kernel,
    chat_id: &str,
    mapping_key: &str,
    reply_msg_id: Option<&str>,
    kind: crate::channels::MappingKind,
) -> Result<(SessionId, bool)> {
    // check-then-act（find→create→save）的全局键锁：dispatch 循环是串行
    // 的，但卡片回调（cfg_model 等，spawned 任务）与 ChannelNewThread RPC
    // 都循环外并发可达——同 key 并发 miss 会各建各的 session，败者成
    // 孤儿（消息静默路由到脱离映射的 session）。锁与 ext_route 同键空间。
    let _guard =
        crate::utils::g_lock::g_lock(format!("channel_route:{channel_name}:{mapping_key}")).await;
    get_or_create_session_locked(
        channel_name,
        store,
        kernel,
        chat_id,
        mapping_key,
        reply_msg_id,
        kind,
    )
    .await
}

/// The lock-free kernel of [`get_or_create_session`]. **The caller must
/// hold the route lock** (`channel_route:{channel_name}:{mapping_key}`,
/// see `g_lock`) across the call — check-then-act is atomic only under
/// it. Exists for callers that already hold the lock for a wider
/// critical section (the watch tee / kind flip), since `g_lock` is not
/// re-entrant.
pub(crate) async fn get_or_create_session_locked(
    channel_name: &str,
    store: &Arc<dyn ChannelStore>,
    kernel: &Kernel,
    chat_id: &str,
    mapping_key: &str,
    reply_msg_id: Option<&str>,
    kind: crate::channels::MappingKind,
) -> Result<(SessionId, bool)> {
    if let Some(sid) = store.find_mapping(channel_name, mapping_key).await? {
        // Dangling-mapping guard: the session may be gone (manual
        // delete_session, a gc purge interrupted between the session and
        // mapping deletes). Reusing a dead id would steer messages into
        // the void — for a watch mapping that silently blackholes the
        // whole chat (mentions suspended, mirror undeliverable). Drop
        // the stale row and fall through to create fresh.
        if kernel.session_store().await.get(&sid).await?.is_some() {
            info!(channel = %channel_name, mapping_key, session_id = %sid.0, "reusing session");
            store
                .update_mapping(channel_name, mapping_key, reply_msg_id, None)
                .await?;
            return Ok((sid, true));
        }
        warn!(channel = %channel_name, mapping_key, session_id = %sid.0, "mapping points at a deleted session; recreating");
        store.delete_mapping(channel_name, mapping_key).await?;
    }

    let (model_key, context_window) = overrides_for_new_channel_session(
        channel_name,
        chat_id,
        mapping_key,
        store,
        &kernel.session_store().await,
    )
    .await?;
    let sid = kernel
        .create_session(CreateSessionInput {
            project_id: None,
            working_dir: None,
            auto_approve_level: Some(crate::permission::Level::Dangerous),
            // NB: ask_user 已整体下线（tools/mod.rs 不注册）；conductor
            // 的 blocklist heuristic 随之惰性（历史上按"路由 channel 能否
            // 渲染问题卡"判定）。
            // (CreateSessionInput::tool_blocklist is a reserved field,
            // currently unused).
            tool_blocklist: vec![],
            model_key,
            context_window,
            // `ext:<source>` 是 ext_route 的伪渠道：同样自动产生会话，
            // 但与 IM 渠道分开记账。
            origin: if channel_name.starts_with("ext:") {
                crate::storage::SessionOrigin::Ext
            } else {
                crate::storage::SessionOrigin::Channel
            },
        })
        .await?;
    store
        .save_mapping(channel_name, mapping_key, &sid, chat_id, reply_msg_id, kind)
        .await?;
    info!(channel = %channel_name, mapping_key, session_id = %sid.0, "created session");
    Ok((sid, false))
}

impl super::ChannelHub {
    /// Resolve (or optionally create) the session mapped to a channel
    /// conversation using the exact key rules of inbound message routing
    /// (`resolve_reply_in_thread` + `effective_mapping_key`).
    pub(crate) async fn resolve_channel_session(
        &self,
        kernel: &Kernel,
        params: crate::channels::ResolveChannelSessionRequest,
    ) -> Result<crate::channels::ResolvedChannelSession> {
        let (_name, config, adapter) = self.resolve_channel(Some(&params.channel), "")?;
        let chat_id = params.chat_id.clone().unwrap_or_default();
        let msg = ChannelMessage {
            external_chat_id: chat_id.clone(),
            external_user_id: String::new(),
            external_message_id: params.message_id.clone(),
            is_mention: false,
            raw_text: None,
            content: Vec::new(),
            image_keys: Vec::new(),
            thread_id: params.thread_id.clone(),
            root_id: params.root_id.clone(),
            parent_id: None,
            is_group: params.is_group,
            create_time: None,
            doc_comment: None,
        };
        let rit = resolve_reply_in_thread(&self.store, &config, &msg).await;
        let mapping_key = match params.mapping_key {
            Some(key) if !key.trim().is_empty() => key,
            _ => {
                effective_mapping_key(&self.store, &adapter, &params.channel, &msg, &chat_id, rit)
                    .await?
            }
        };

        if !params.create {
            let sid = self
                .store
                .find_mapping(&params.channel, &mapping_key)
                .await?;
            return Ok(crate::channels::ResolvedChannelSession {
                session_id: sid,
                mapping_key,
                created: false,
            });
        }

        if chat_id.is_empty() {
            return Err(crate::types::KernelError::tool(
                "chat_id is required when create = true",
            ));
        }
        let anchor = reply_anchor(&msg, rit);
        let (sid, reused) = get_or_create_session(
            &params.channel,
            &self.store,
            kernel,
            &chat_id,
            &mapping_key,
            anchor.as_deref(),
            crate::channels::MappingKind::Normal,
        )
        .await?;
        Ok(crate::channels::ResolvedChannelSession {
            session_id: Some(sid),
            mapping_key,
            created: !reused,
        })
    }
}

/// The session's model key, or what a fresh session would resolve to
/// (threads inherit the chat session's explicit choice). Read-only.
pub(crate) async fn session_model_key(
    channel_name: &str,
    store: &Arc<dyn ChannelStore>,
    kernel: &Kernel,
    chat_id: &str,
    mapping_key: &str,
) -> Result<String> {
    if let Some(sid) = store.find_mapping(channel_name, mapping_key).await? {
        return Ok(kernel.get_session_model(&sid).await);
    }
    Ok(model_key_for_new_channel_session(
        channel_name,
        chat_id,
        mapping_key,
        store,
        &kernel.session_store().await,
    )
    .await?
    .unwrap_or_else(|| kernel.default_model_key()))
}

/// Resolve the persisted model key for a newly-created channel session.
/// Thread sessions inherit an explicit model choice from their parent chat
/// session. Missing mappings, sessions, or model keys intentionally yield
/// `None`, allowing runtime model resolution to use the configured default
/// without persisting it.
pub(crate) async fn model_key_for_new_channel_session(
    channel_name: &str,
    chat_id: &str,
    mapping_key: &str,
    channel_store: &Arc<dyn ChannelStore>,
    session_store: &Arc<dyn SessionStore>,
) -> Result<Option<String>> {
    Ok(overrides_for_new_channel_session(
        channel_name,
        chat_id,
        mapping_key,
        channel_store,
        session_store,
    )
    .await?
    .0)
}

/// The persisted overrides a newly-created channel session inherits from
/// its parent chat session: explicit model choice AND the settings bag's
/// `context_window`（thread 继承对称于 `model_key`，见
/// docs/design/session-context-window.md）。Missing mappings or sessions
/// intentionally yield `(None, None)` — runtime resolution then follows
/// the configured defaults without persisting anything.
pub(crate) async fn overrides_for_new_channel_session(
    channel_name: &str,
    chat_id: &str,
    mapping_key: &str,
    channel_store: &Arc<dyn ChannelStore>,
    session_store: &Arc<dyn SessionStore>,
) -> Result<(Option<String>, Option<u32>)> {
    if mapping_key == chat_id {
        return Ok((None, None));
    }

    let Some(parent_session_id) = channel_store.find_mapping(channel_name, chat_id).await? else {
        return Ok((None, None));
    };

    let Some(session) = session_store.get(&parent_session_id).await? else {
        return Ok((None, None));
    };

    Ok((
        session.model_key,
        session.settings.and_then(|s| s.context_window),
    ))
}
