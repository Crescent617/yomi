use kernel::event::{Event, UserEvent};
use kernel::permission::Level;
use kernel::tools::AskUserResponse;
use kernel::types::{ContentBlock, SessionId};
use tauri::{AppHandle, Emitter, State};

use crate::error::GuiError;
use crate::state::AppState;

fn replace_user_event_content(
    event_value: &mut serde_json::Value,
    pointer: &str,
    content: &[ContentBlock],
) {
    if let Some(blocks) = event_value
        .pointer_mut(pointer)
        .and_then(|value| value.as_array_mut())
    {
        *blocks = content
            .iter()
            .map(|block| serde_json::to_value(block).unwrap_or_default())
            .collect();
    }
}

fn parse_level(s: &str) -> Result<Level, GuiError> {
    match s.to_lowercase().as_str() {
        "safe" => Ok(Level::Safe),
        "caution" => Ok(Level::Caution),
        "dangerous" => Ok(Level::Dangerous),
        _ => Err(GuiError::unknown(format!("Unknown permission level: {s}"))),
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn send_message(
    state: State<'_, AppState>,
    session_id: String,
    content: String,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    let block = ContentBlock::Text { text: content };
    coord
        .send_message(&sid, vec![block])
        .await
        .map_err(GuiError::kernel)?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn send_message_blocks(
    state: State<'_, AppState>,
    session_id: String,
    blocks: Vec<ContentBlock>,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord
        .send_message(&sid, blocks)
        .await
        .map_err(GuiError::kernel)?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn subscribe(
    state: State<'_, AppState>,
    app_handle: AppHandle,
    window: tauri::WebviewWindow,
    session_id: String,
    after_event_id: Option<String>,
) -> Result<(), GuiError> {
    let subscriber = window.label().to_string();

    // Join the existing pump when one is alive: every window receives the
    // app-wide broadcast, so a second subscriber only needs to register
    // its interest to keep the pump running.
    {
        let mut subscriptions = state.event_subscriptions.lock().await;
        if let Some(entry) = subscriptions.get_mut(&session_id) {
            if !entry.task.is_finished() {
                entry.subscribers.insert(subscriber.clone());
                drop(subscriptions);
                if subscriber == "main" {
                    *state.active_session.lock().await = Some(session_id);
                }
                return Ok(());
            }
        }
    }

    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id.clone());
    let after = after_event_id.map(kernel::types::EventId::from);
    let mut rx = match coord.subscribe_session_events(&sid, after.clone()).await {
        Ok(rx) => rx,
        Err(_) => {
            coord
                .restore_session(&sid)
                .await
                .map_err(GuiError::kernel)?;
            coord
                .subscribe_session_events(&sid, after)
                .await
                .map_err(GuiError::kernel)?
        }
    };

    let generation = state.next_event_generation();
    let sid_cleanup = session_id.clone();
    let subscriptions_cleanup = state.event_subscriptions.clone();
    let handle = tokio::spawn(async move {
        while let Some((_, envelope)) = rx.recv().await {
            let event_id = envelope.event_id.to_string();
            let event = envelope.event;
            let mut event_value = serde_json::to_value(&event).unwrap_or_default();

            match event {
                Event::User(UserEvent::Message { ref content, .. }) => {
                    replace_user_event_content(&mut event_value, "/user/message/content", content);
                }
                Event::User(UserEvent::Steer { ref content, .. }) => {
                    replace_user_event_content(&mut event_value, "/user/steer/content", content);
                }
                _ => {}
            }

            let payload = serde_json::json!({
                "session_id": sid,
                "event_id": event_id,
                "event": event_value,
            });
            let _ = app_handle.emit("kernel:event", payload);
        }
        let mut map = subscriptions_cleanup.lock().await;
        // A finished pump may already have been replaced by a respawn;
        // only evict the entry still owned by this generation.
        if map
            .get(&sid_cleanup)
            .is_some_and(|entry| entry.generation == generation)
        {
            map.remove(&sid_cleanup);
        }
    });

    {
        let mut subscriptions = state.event_subscriptions.lock().await;
        match subscriptions.get_mut(&session_id) {
            // Replace the dead pump in place, keeping existing subscribers.
            Some(entry) => {
                // A concurrent subscribe may have won the spawn race while
                // we awaited the kernel subscription; never leave its live
                // pump detached (two pumps would double-emit every event).
                if !entry.task.is_finished() {
                    entry.task.abort();
                }
                entry.task = handle;
                entry.generation = generation;
                entry.subscribers.insert(subscriber.clone());
            }
            None => {
                let mut entry = crate::state::EventSubscription::new(handle, generation);
                entry.subscribers.insert(subscriber.clone());
                subscriptions.insert(session_id.clone(), entry);
            }
        }
    }

    if subscriber == "main" {
        let mut guard = state.active_session.lock().await;
        *guard = Some(session_id);
    }
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn unsubscribe(
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    session_id: String,
) -> Result<(), GuiError> {
    let subscriber = window.label().to_string();
    {
        let mut subscriptions = state.event_subscriptions.lock().await;
        if let Some(entry) = subscriptions.get_mut(&session_id) {
            entry.subscribers.remove(&subscriber);
            if entry.subscribers.is_empty() {
                let entry = subscriptions
                    .remove(&session_id)
                    .expect("entry checked present above");
                entry.task.abort();
            }
        }
    }
    if subscriber == "main" {
        let mut guard = state.active_session.lock().await;
        if guard.as_ref() == Some(&session_id) {
            *guard = None;
        }
    }
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_messages(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<serde_json::Value>, GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    let messages = coord.list_messages(&sid).await.map_err(GuiError::kernel)?;
    let values: Vec<_> = messages
        .into_iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(values)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_session(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<serde_json::Value, GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    let status = coord.get_session(&sid).await.map_err(GuiError::kernel)?;
    Ok(serde_json::to_value(status)?)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_session_rules(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<serde_json::Value, GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    let rules = coord
        .get_session_rules(&sid)
        .await
        .map_err(GuiError::kernel)?;
    Ok(serde_json::to_value(rules)?)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_todos(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<serde_json::Value, GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    match coord.get_todos(&sid).await.map_err(GuiError::kernel)? {
        Some(json_str) => {
            let parsed: serde_json::Value = serde_json::from_str(&json_str)
                .map_err(|e| GuiError::unknown(format!("Invalid todo JSON: {e}")))?;
            Ok(parsed)
        }
        None => Ok(serde_json::json!({ "todos": [] })),
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_session(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord.cancel(&sid).await.map_err(GuiError::kernel)?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn respond_permission(
    state: State<'_, AppState>,
    session_id: String,
    req_id: String,
    approved: bool,
    remember: bool,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord
        .send_permission_response(&sid, &req_id, approved, remember)
        .await
        .map_err(GuiError::kernel)?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn respond_ask_user(
    state: State<'_, AppState>,
    session_id: String,
    req_id: String,
    answers: Vec<(String, String)>,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    let response = AskUserResponse {
        answers: answers.into_iter().collect(),
    };
    coord
        .send_ask_user_response(&sid, &req_id, response)
        .await
        .map_err(GuiError::kernel)?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn compact_session(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord
        .compact_session(&sid)
        .await
        .map_err(GuiError::kernel)?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn set_permission_level(
    state: State<'_, AppState>,
    session_id: String,
    level: String,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    let level = parse_level(&level)?;
    coord
        .set_permission_level(&sid, level)
        .await
        .map_err(GuiError::kernel)?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn rename_session(
    state: State<'_, AppState>,
    session_id: String,
    title: String,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord
        .rename_session(&sid, title)
        .await
        .map_err(GuiError::kernel)?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn send_steer(
    state: State<'_, AppState>,
    session_id: String,
    blocks: Vec<ContentBlock>,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord
        .send_steer(&sid, blocks)
        .await
        .map_err(GuiError::kernel)?;
    Ok(())
}

/// `/btw` 旁问：返回 `request_id（前端据此关联` `"btw"` 事件流）。
#[tauri::command(rename_all = "snake_case")]
pub async fn btw(
    state: State<'_, AppState>,
    session_id: String,
    question: String,
    request_id: Option<String>,
) -> Result<String, GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    let id = coord
        .btw(&sid, question, request_id)
        .await
        .map_err(GuiError::kernel)?;
    Ok(id.0.to_string())
}

/// `/channel connect` 扫码连接：申请二维码链接。
#[tauri::command(rename_all = "snake_case")]
pub async fn channel_connect_begin(
    state: State<'_, AppState>,
    platform: String,
    domain: Option<String>,
) -> Result<kernel::channels::connect::ConnectBegin, GuiError> {
    let coord = state.kernel_snapshot();
    coord
        .channel_connect_begin(platform, domain)
        .await
        .map_err(GuiError::kernel)
}

/// `/channel connect` 扫码连接：轮询状态；success 时凭据已写配置并触发重启。
#[tauri::command(rename_all = "snake_case")]
pub async fn channel_connect_poll(
    state: State<'_, AppState>,
    connect_id: String,
    verify_code: Option<String>,
) -> Result<kernel::channels::connect::ConnectPoll, GuiError> {
    let coord = state.kernel_snapshot();
    coord
        .channel_connect_poll(connect_id, verify_code)
        .await
        .map_err(GuiError::kernel)
}

/// `/channel connect` 连接通道：取消。
#[tauri::command(rename_all = "snake_case")]
pub async fn channel_connect_cancel(
    state: State<'_, AppState>,
    connect_id: String,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    coord
        .channel_connect_cancel(connect_id)
        .await
        .map_err(GuiError::kernel)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mailbox_snapshot(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<kernel::comms::MailboxSnapshot, GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord.mailbox_snapshot(&sid).await.map_err(GuiError::kernel)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn remove_mailbox_item(
    state: State<'_, AppState>,
    session_id: String,
    item_id: String,
) -> Result<bool, GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord
        .remove_mailbox_item(&sid, &item_id)
        .await
        .map_err(GuiError::kernel)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn steer_mailbox_item(
    state: State<'_, AppState>,
    session_id: String,
    item_id: String,
) -> Result<bool, GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord
        .steer_mailbox_item(&sid, &item_id)
        .await
        .map_err(GuiError::kernel)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn continue_session(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<(), GuiError> {
    let coord = state.kernel_snapshot();
    let sid = SessionId::from(session_id);
    coord.send_continue(&sid).await.map_err(GuiError::kernel)?;
    Ok(())
}
