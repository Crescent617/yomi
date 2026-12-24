use crate::cron::CronJobId;
use crate::kernel::CreateSessionInput;
use crate::kernel::Kernel;
use crate::server::channel_subscription;
use crate::server::KernelServer;
use crate::types::{EventId, ProjectId, Result, SessionId};
use crate::wire::{ReqMethod, RespBody, RpcError, WireMsg};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};

/// Key of the all-sessions subscription in a connection's subscription map
/// (session IDs are ULIDs, so "*" can never collide with a real one).
const ALL_SUBSCRIPTION_KEY: &str = "*";

/// 预留生命周期容量并延迟发送重启信号：容量现在就占住，发送等当前
/// RPC 应答送达调用方之后再进行。`ReqMethod::Restart` 与 /bind 成功
/// 路径共用。
fn schedule_daemon_restart(
    restart_tx: &mpsc::Sender<()>,
) -> std::result::Result<(), mpsc::error::TrySendError<mpsc::Sender<()>>> {
    let permit = restart_tx.clone().try_reserve_owned()?;
    tokio::spawn(async move {
        // Keep the server alive long enough for the queued RPC response
        // to reach the caller, while reserving lifecycle capacity now.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        permit.send(());
    });
    Ok(())
}

impl KernelServer {
    pub(crate) async fn dispatch_request(
        &self,
        subscriptions: Arc<RwLock<HashMap<String, tokio::task::JoinHandle<()>>>>,
        send_tx: mpsc::Sender<WireMsg>,
        cancel: tokio_util::sync::CancellationToken,
        _conn_id: &str,
        method: ReqMethod,
    ) -> RespBody {
        match method {
            // ── Extension（source 路由）──────────────────────────────
            ReqMethod::RouteSession { source, key } | ReqMethod::ExtRoute { source, key } => {
                rpc_body("route_session_failed", self.kernel.ext_route(&source, &key).await.map(
                    |(sid, created)| {
                        serde_json::json!({ "session_id": sid.0.to_string(), "created": created })
                    },
                ))
            }

            // ── Extension packages（扩展包）────────────────────────────
            ReqMethod::ExtensionInstall { source } => rpc_body(
                "extension_install_failed",
                self.kernel
                    .extension_install(source)
                    .await
                    .and_then(|report| {
                        serde_json::to_value(report)
                            .map_err(|e| crate::types::KernelError::serde(e.to_string()))
                    }),
            ),
            ReqMethod::ExtensionList => rpc_body(
                "extension_list_failed",
                self.kernel.extension_list().await,
            ),
            ReqMethod::ExtensionRemove { name } => rpc_body(
                "extension_remove_failed",
                self.kernel
                    .extension_remove(name)
                    .await
                    .and_then(|report| {
                        serde_json::to_value(report)
                            .map_err(|e| crate::types::KernelError::serde(e.to_string()))
                    }),
            ),
            ReqMethod::PreviewSystemPrompt {
                working_dir,
                session_id,
                chat_id,
            } => rpc_body(
                "preview_system_prompt_failed",
                self.kernel
                    .preview_system_prompt(working_dir, session_id, chat_id)
                    .await,
            ),

            // ── MCP ────────────────────────────────────────────────────
            ReqMethod::McpList => {
                rpc_body("mcp_list_failed", self.kernel.mcp_list_rpc().await)
            }
            ReqMethod::McpTest { name } => rpc_body(
                "mcp_test_failed",
                self.kernel.mcp_test_rpc(name).await,
            ),
            ReqMethod::McpReconnect { name } => rpc_body(
                "mcp_reconnect_failed",
                self.kernel.mcp_reconnect_rpc(name).await,
            ),
            ReqMethod::McpReload => {
                rpc_body("mcp_reload_failed", self.kernel.mcp_reload_rpc().await)
            }

            // ── Config ───────────────────────────────────────────────────
            ReqMethod::GetConfig => {
                // 读路径与写路径同源：store.path() 是配置路径的唯一事实
                // 源（YOMI_CONFIG 指向不存在文件时，旧的 discover/write
                // 双链会 set 写 A、get 读 B）。
                rpc_body(
                    "get_config_failed",
                    crate::config::Config::get_kernel_config_from(
                        self.kernel.config_store().path(),
                    ),
                )
            }
            ReqMethod::SetConfig { content } => {
                // 写盘路径单点化：store.path() 是配置路径的唯一事实源
                // （与 reload 读盘同一路径），且与 reload 的
                // prepare→commit 共用一把锁串行（TOCTOU 修复）——
                // 写盘不再被 reload 窗口静默架空。
                rpc_body(
                    "set_config_failed",
                    self.kernel
                        .config_store()
                        .set_config_guarded(&content)
                        .await
                        .map(|()| serde_json::Value::Null),
                )
            }
            ReqMethod::Restart => {
                let Some(restart_tx) = &self.restart_tx else {
                    return rpc_error(
                        "restart_unavailable",
                        "daemon restart is not supported by this server",
                    );
                };
                match schedule_daemon_restart(restart_tx) {
                    Ok(()) => RespBody::Ok {
                        result: serde_json::Value::Null,
                    },
                    Err(error) => rpc_error(
                        "restart_unavailable",
                        format!("failed to request daemon restart: {error}"),
                    ),
                }
            }
            ReqMethod::Reload => rpc_body("reload_failed", self.kernel.reload_config().await),
            ReqMethod::ConfigStatus => {
                rpc_body("config_status_failed", Ok(self.kernel.config_status()))
            }
            ReqMethod::ChannelConnectBegin { platform, domain } => rpc_body(
                "channel_bind_begin_failed",
                self.kernel
                    .connect_sessions
                    .begin(&platform, domain.as_deref())
                    .await
                    .and_then(|b| {
                        serde_json::to_value(b)
                            .map_err(|e| crate::types::KernelError::Serde(e.to_string()))
                    }),
            ),
            ReqMethod::ChannelConnectPoll {
                connect_id,
                verify_code,
            } => {
                match self
                    .kernel
                    .connect_sessions
                    .poll(&connect_id, verify_code.as_deref())
                    .await
                {
                    Err(e) => rpc_error("channel_bind_poll_failed", e.to_string()),
                    Ok(poll) => {
                        // 凭据写配置已在 poll 内完成；daemon 侧额外触发重启
                        // 使新通道生效，mark_restart_signalled 保证只触发一次。
                        if poll.status == "success"
                            && self
                                .kernel
                                .connect_sessions
                                .mark_restart_signalled(&connect_id)
                                .await
                        {
                            match &self.restart_tx {
                                Some(restart_tx) => {
                                    if let Err(e) = schedule_daemon_restart(restart_tx) {
                                        tracing::warn!(
                                            "bind: request daemon restart failed: {e}"
                                        );
                                    }
                                }
                                None => {
                                    tracing::warn!(
                                        "bind: this server cannot restart the daemon; \
                                         the bound channel applies on the next restart"
                                    );
                                }
                            }
                        }
                        rpc_body(
                            "channel_bind_poll_failed",
                            serde_json::to_value(poll).map_err(|e| {
                                crate::types::KernelError::Serde(e.to_string())
                            }),
                        )
                    }
                }
            }
            ReqMethod::ChannelConnectCancel { connect_id } => {
                self.kernel.connect_sessions.cancel(&connect_id).await;
                RespBody::Ok {
                    result: serde_json::Value::Null,
                }
            }
            ReqMethod::ReadFile {
                source,
                offset,
                limit,
            } => {
                let data_dir = self.kernel.data_dir().await;
                rpc_body(
                    "read_file_failed",
                    crate::utils::file_read::read_file(&source, &data_dir, offset, limit).await,
                )
            }

            // ── Remote fs（GUI 远程文件能力）───────────────────────────
            ReqMethod::FsListDir { path } => {
                fs_body(crate::utils::fs_ops::list_dir(path.as_deref()).await)
            }
            ReqMethod::FsStat { path } => fs_body(crate::utils::fs_ops::stat(&path).await),
            ReqMethod::FsReadFile {
                path,
                offset,
                limit,
            } => fs_body(crate::utils::fs_ops::read_file(&path, offset, limit).await),
            ReqMethod::FsWriteFile {
                path,
                data_base64,
                create_dirs,
                expected_mtime_ms,
            } => fs_body(crate::utils::fs_ops::write_file(
                &path,
                &data_base64,
                create_dirs,
                expected_mtime_ms,
            )
            .await),
            ReqMethod::FsCreateDir { path, recursive } => {
                fs_body(crate::utils::fs_ops::create_dir(&path, recursive).await)
            }

            // ── Project ──────────────────────────────────────────────────
            ReqMethod::ListProjects => {
                rpc_body("list_projects_failed", self.kernel.list_projects().await)
            }
            ReqMethod::CreateProject {
                dir,
                name,
                instruction,
            } => rpc_body(
                "create_project_failed",
                self.kernel.create_project(dir.into(), name, instruction).await,
            ),
            ReqMethod::GetProject { project_id } => rpc_body(
                "get_project_failed",
                self.kernel.get_project(&ProjectId::from(project_id)).await,
            ),
            ReqMethod::RenameProject { project_id, name } => rpc_body(
                "rename_project_failed",
                self.kernel
                    .update_project(&ProjectId::from(project_id), Some(name), None)
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::UpdateProject {
                project_id,
                name,
                instruction,
            } => rpc_body(
                "update_project_failed",
                self.kernel
                    .update_project(&ProjectId::from(project_id), name, instruction)
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::DeleteProject { project_id } => {
                let pid = ProjectId::from(project_id);
                let result = self.kernel.delete_project(&pid).await;
                if let Ok(report) = &result {
                    // Drop buffered events of deleted sessions
                    for sid in &report.sessions {
                        self.cleanup_session(sid);
                    }
                }
                rpc_body("delete_project_failed", result)
            }

            // ── Session ──────────────────────────────────────────────────
            ReqMethod::CreateSession {
                project_id,
                working_dir,
                auto_approve_level,
                model_key,
            } => {
                let input = CreateSessionInput {
                    project_id: project_id.map(ProjectId::from),
                    working_dir: working_dir.map(std::path::PathBuf::from),
                    auto_approve_level,
                    tool_blocklist: Vec::new(),
                    model_key,
                    context_window: None,
                    origin: crate::storage::SessionOrigin::User,
                };
                rpc_body(
                    "create_session_failed",
                    self.kernel.create_session(input).await.map(|sid| sid.0),
                )
            }
            ReqMethod::RestoreSession { session_id } => {
                let sid = SessionId::from(session_id);
                rpc_body(
                    "restore_session_failed",
                    self.kernel.restore_session(&sid).await.map(|sid| sid.0),
                )
            }
            ReqMethod::ForkSession {
                parent_id,
                auto_approve_level,
            } => {
                let parent = SessionId::from(parent_id);
                rpc_body(
                    "fork_session_failed",
                    self.kernel
                        .fork_session(&parent, auto_approve_level)
                        .await
                        .map(|sid| sid.0),
                )
            }
            ReqMethod::SendMessage { session_id, blocks } => {
                if !self.kernel.intake_open() {
                    return rpc_error(
                        "shutting_down",
                        "daemon is shutting down; please retry shortly",
                    );
                }
                rpc_body(
                    "send_message_failed",
                    self.kernel
                        .send_message(&SessionId::from(session_id), blocks)
                        .await
                        .map(|()| serde_json::Value::Null),
                )
            }
            ReqMethod::Btw {
                session_id,
                question,
                request_id,
            } => {
                if !self.kernel.intake_open() {
                    return rpc_error(
                        "shutting_down",
                        "daemon is shutting down; please retry shortly",
                    );
                }
                rpc_body(
                    "btw_failed",
                    self.kernel
                        .btw(&SessionId::from(session_id), question, request_id)
                        .await
                        .map(|id| id.0.to_string()),
                )
            }
            ReqMethod::ListSessionSkills { session_id } => rpc_body(
                "list_session_skills_failed",
                self.kernel
                    .list_session_skills(&SessionId::from(session_id))
                    .await,
            ),
            ReqMethod::Command { session_id, cmd } => {
                if !self.kernel.intake_open() {
                    return rpc_error(
                        "shutting_down",
                        "daemon is shutting down; please retry shortly",
                    );
                }
                let sid = SessionId::from(session_id);
                rpc_body(
                    "command_failed",
                    dispatch_command(&self.kernel, &sid, cmd).await,
                )
            }
            ReqMethod::Subscribe {
                session_id,
                after_event_id,
            } => {
                let mut subs = subscriptions.write().await;
                if let Some(old) = subs.remove(&session_id) {
                    old.abort();
                }
                let handle = self.spawn_subscription(
                    session_id.clone(),
                    after_event_id,
                    send_tx.clone(),
                    cancel.clone(),
                );
                subs.insert(session_id, handle);
                RespBody::Ok {
                    result: serde_json::Value::Null,
                }
            }
            ReqMethod::Unsubscribe { session_id } => {
                if let Some(handle) = subscriptions.write().await.remove(&session_id) {
                    handle.abort();
                }
                RespBody::Ok {
                    result: serde_json::Value::Null,
                }
            }
            ReqMethod::SubscribeAll => {
                let mut subs = subscriptions.write().await;
                if let Some(old) = subs.remove(ALL_SUBSCRIPTION_KEY) {
                    old.abort();
                }
                let handle = self.spawn_all_subscription(send_tx.clone(), cancel.clone());
                subs.insert(ALL_SUBSCRIPTION_KEY.to_string(), handle);
                RespBody::Ok {
                    result: serde_json::Value::Null,
                }
            }
            ReqMethod::UnsubscribeAll => {
                if let Some(handle) = subscriptions.write().await.remove(ALL_SUBSCRIPTION_KEY) {
                    handle.abort();
                }
                RespBody::Ok {
                    result: serde_json::Value::Null,
                }
            }
            ReqMethod::SubscribeChannelEvents { channel, raw } => {
                let Some(hub) = self.kernel.channel_manager() else {
                    return rpc_error("subscribe_channel_events_failed", "no channels are running");
                };
                let mut subs = subscriptions.write().await;
                if let Some(old) = subs.remove(channel_subscription::KEY) {
                    old.abort();
                }
                let handle = channel_subscription::spawn(
                    &hub,
                    send_tx.clone(),
                    cancel.clone(),
                    channel,
                    raw,
                );
                subs.insert(channel_subscription::KEY.to_string(), handle);
                RespBody::Ok {
                    result: serde_json::Value::Null,
                }
            }
            ReqMethod::UnsubscribeChannelEvents => {
                if let Some(handle) = subscriptions
                    .write()
                    .await
                    .remove(channel_subscription::KEY)
                {
                    handle.abort();
                }
                RespBody::Ok {
                    result: serde_json::Value::Null,
                }
            }
            ReqMethod::ResolveChannelSession {
                channel,
                chat_id,
                thread_id,
                root_id,
                message_id,
                is_group,
                mapping_key,
                create,
            } => rpc_body(
                "resolve_channel_session_failed",
                async {
                    let hub = self.kernel.channel_manager().ok_or_else(|| {
                        crate::types::KernelError::Config("no channels are running".to_string())
                    })?;
                    let res = hub
                        .resolve_channel_session(
                            &self.kernel,
                            crate::channels::ResolveChannelSessionRequest {
                                channel,
                                chat_id,
                                thread_id,
                                root_id,
                                message_id,
                                is_group,
                                mapping_key,
                                create,
                            },
                        )
                        .await?;
                    Ok(serde_json::to_value(res)?)
                }
                .await,
            ),
            ReqMethod::ListMessages {
                session_id,
                before,
                limit,
            } => {
                let sid = SessionId::from(session_id);
                if before.is_none() && limit.is_none() {
                    // 不带分页参数保持旧版全量 JSON 数组响应（兼容旧 GUI/TUI/CLI）。
                    rpc_body("list_messages_failed", self.kernel.list_messages(&sid).await)
                } else {
                    rpc_body(
                        "list_messages_failed",
                        self.kernel
                            .list_messages_window(&sid, before.as_deref(), limit)
                            .await,
                    )
                }
            }
            ReqMethod::ReadSessionJsonl {
                session_id,
                before_offset,
                after_offset,
            } => rpc_body(
                "read_session_jsonl_failed",
                self.kernel
                    .read_session_jsonl(&SessionId::from(session_id), before_offset, after_offset)
                    .await,
            ),
            ReqMethod::GetSession { session_id } => rpc_body(
                "get_session_failed",
                self.kernel.get_session(&SessionId::from(session_id)).await,
            ),
            ReqMethod::GetRules { session_id } => rpc_body(
                "get_rules_failed",
                self.kernel
                    .get_session_rules(&SessionId::from(session_id))
                    .await,
            ),
            ReqMethod::ToolCall {
                session_id,
                name,
                arguments,
            } => rpc_body(
                "tool_call_failed",
                self.kernel
                    .execute_tool_call(&session_id, &name, arguments)
                    .await,
            ),
            ReqMethod::ToolDescribe { session_id, name } => rpc_body(
                "tool_describe_failed",
                self.kernel.describe_tool(&session_id, &name).await,
            ),
            ReqMethod::DeleteSession { session_id } => {
                let sid = SessionId::from(session_id);
                let result = self
                    .kernel
                    .delete_session(&sid)
                    .await
                    .map(|()| serde_json::Value::Null);
                if result.is_ok() {
                    self.cleanup_session(&sid);
                }
                rpc_body("delete_failed", result)
            }
            ReqMethod::ClearSession { session_id } => {
                let sid = SessionId::from(session_id);
                rpc_body(
                    "clear_session_failed",
                    self.kernel
                        .clear_session(&sid)
                        .map(|()| serde_json::Value::Null),
                )
            }
            ReqMethod::MailboxSnapshot { session_id } => {
                let sid = SessionId::from(session_id);
                ok_body(self.kernel.mailbox_snapshot(&sid).await)
            }
            ReqMethod::RemoveMailboxItem {
                session_id,
                item_id,
            } => {
                let sid = SessionId::from(session_id);
                let removed = self.kernel.remove_mailbox_item(&sid, &item_id).await;
                ok_body(serde_json::json!({ "removed": removed }))
            }
            ReqMethod::SteerMailboxItem {
                session_id,
                item_id,
            } => {
                let sid = SessionId::from(session_id);
                let moved = self.kernel.steer_mailbox_item(&sid, &item_id).await;
                ok_body(serde_json::json!({ "moved": moved }))
            }
            ReqMethod::ClearMailbox { session_id, scope } => {
                let sid = SessionId::from(session_id);
                let removed = self.kernel.clear_mailbox(&sid, scope).await;
                ok_body(serde_json::json!({ "removed": removed }))
            }
            ReqMethod::ListSessions {
                project_id,
                scope,
                origins,
                before,
                limit,
            } => {
                let pid = project_id.as_ref().map(|p| ProjectId::from(p.clone()));
                let result = self
                    .kernel
                    .list_sessions(pid.as_ref(), scope, origins.as_deref(), before, limit)
                    .await;
                rpc_body("list_sessions_failed", result)
            }
            ReqMethod::ListRunningSessions => rpc_body(
                "list_running_sessions_failed",
                self.kernel.list_running_sessions().await,
            ),
            ReqMethod::ListSubagents { parent_session_id } => rpc_body(
                "list_subagents_failed",
                self.kernel
                    .list_subagents(&SessionId::from(parent_session_id))
                    .await,
            ),
            ReqMethod::GetCheckpoints { session_id } => rpc_body(
                "get_checkpoints_failed",
                self.kernel
                    .get_checkpoints(&SessionId::from(session_id))
                    .await,
            ),
            ReqMethod::GetTodos { session_id } => rpc_body(
                "get_todos_failed",
                self.kernel.get_todos(&SessionId::from(session_id)).await,
            ),
            ReqMethod::RenameSession { session_id, title } => rpc_body(
                "rename_session_failed",
                self.kernel
                    .rename_session(&SessionId::from(session_id), title)
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::PinSession {
                session_id,
                icon_emoji,
            } => rpc_body(
                "pin_session_failed",
                self.kernel
                    .pin_session(&SessionId::from(session_id), icon_emoji)
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::UnpinSession { session_id } => rpc_body(
                "unpin_session_failed",
                self.kernel
                    .unpin_session(&SessionId::from(session_id))
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::SetPinnedSessionEmoji {
                session_id,
                icon_emoji,
            } => rpc_body(
                "set_pinned_session_emoji_failed",
                self.kernel
                    .set_pinned_session_emoji(&SessionId::from(session_id), icon_emoji)
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::ListPinnedSessions => rpc_body(
                "list_pinned_sessions_failed",
                self.kernel.list_pinned_sessions().await,
            ),
            ReqMethod::AddFavorite { input } => {
                rpc_body("add_favorite_failed", self.kernel.add_favorite(input).await)
            }
            ReqMethod::RemoveFavorite { favorite_id } => rpc_body(
                "remove_favorite_failed",
                self.kernel
                    .remove_favorite(&favorite_id)
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::RemoveFavoriteByMessage {
                session_id,
                message_id,
            } => rpc_body(
                "remove_favorite_by_message_failed",
                self.kernel
                    .remove_favorite_by_message(
                        &SessionId::from(session_id),
                        &crate::types::MessageId::from(message_id),
                    )
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::ListFavorites {
                query,
                limit,
                offset,
            } => rpc_body(
                "list_favorites_failed",
                self.kernel.list_favorites(query, limit, offset).await,
            ),
            ReqMethod::UpdateFavoriteNote { favorite_id, note } => rpc_body(
                "update_favorite_note_failed",
                self.kernel
                    .update_favorite_note(&favorite_id, note)
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::ShutdownSession { session_id: _ } => RespBody::Ok {
                result: serde_json::Value::Null,
            },

            // ── Cron Job ──────────────────────────────────────────────────
            ReqMethod::CreateCronJob {
                name,
                schedule,
                action,
                max_runs,
                expires_at,
                precheck,
            } => {
                let input = crate::cron::CreateCronJobInput {
                    name,
                    schedule,
                    action,
                    max_runs,
                    expires_at,
                    precheck,
                };
                match self.kernel.create_cron_job(input).await {
                    Ok(job_id) => ok_body(JobIdResponse {
                        job_id: job_id.0.to_string(),
                    }),
                    Err(e) => RespBody::Err {
                        error: RpcError {
                            code: "create_cron_job_failed".to_string(),
                            message: e.to_string(),
                            detail: None,
                        },
                    },
                }
            }
            ReqMethod::ListCronJobs { status, limit } => {
                let status = status.and_then(|s| s.parse().ok());
                match self.kernel.list_cron_jobs(status, limit).await {
                    Ok(jobs) => RespBody::Ok {
                        result: match serde_json::to_value(jobs) {
                            Ok(v) => v,
                            Err(e) => {
                                return RespBody::Err {
                                    error: RpcError {
                                        code: "serialize_error".to_string(),
                                        message: e.to_string(),
                                        detail: None,
                                    },
                                };
                            }
                        },
                    },
                    Err(e) => RespBody::Err {
                        error: RpcError {
                            code: "list_cron_jobs_failed".to_string(),
                            message: e.to_string(),
                            detail: None,
                        },
                    },
                }
            }
            ReqMethod::GetCronJob { job_id } => {
                match self.kernel.get_cron_job(&CronJobId::from(job_id)).await {
                    Ok(Some(job)) => RespBody::Ok {
                        result: match serde_json::to_value(job) {
                            Ok(v) => v,
                            Err(e) => {
                                return RespBody::Err {
                                    error: RpcError {
                                        code: "serialize_error".to_string(),
                                        message: e.to_string(),
                                        detail: None,
                                    },
                                };
                            }
                        },
                    },
                    Ok(None) => RespBody::Ok {
                        result: serde_json::Value::Null,
                    },
                    Err(e) => RespBody::Err {
                        error: RpcError {
                            code: "get_cron_job_failed".to_string(),
                            message: e.to_string(),
                            detail: None,
                        },
                    },
                }
            }
            ReqMethod::UpdateCronJob {
                job_id,
                name,
                schedule,
                action,
                status,
                max_runs,
                expires_at,
                precheck,
            } => {
                let status = status.and_then(|s| s.parse().ok());
                let input = crate::cron::UpdateCronJobInput {
                    name,
                    schedule,
                    action,
                    status,
                    max_runs,
                    expires_at,
                    precheck,
                    ..Default::default()
                };
                match self
                    .kernel
                    .update_cron_job(&CronJobId::from(job_id), input)
                    .await
                {
                    Ok(updated) => RespBody::Ok {
                        result: serde_json::Value::Bool(updated),
                    },
                    Err(e) => RespBody::Err {
                        error: RpcError {
                            code: "update_cron_job_failed".to_string(),
                            message: e.to_string(),
                            detail: None,
                        },
                    },
                }
            }
            ReqMethod::DeleteCronJob { job_id } => {
                match self.kernel.delete_cron_job(&CronJobId::from(job_id)).await {
                    Ok(deleted) => RespBody::Ok {
                        result: serde_json::Value::Bool(deleted),
                    },
                    Err(e) => RespBody::Err {
                        error: RpcError {
                            code: "delete_cron_job_failed".to_string(),
                            message: e.to_string(),
                            detail: None,
                        },
                    },
                }
            }

            ReqMethod::TriggerCronJob { job_id } => {
                if !self.kernel.intake_open() {
                    return rpc_error(
                        "shutting_down",
                        "daemon is shutting down; please retry shortly",
                    );
                }
                match self.kernel.trigger_cron_job(&CronJobId::from(job_id)).await {
                    Ok(()) => RespBody::Ok {
                        result: serde_json::Value::Null,
                    },
                    Err(e) => RespBody::Err {
                        error: RpcError {
                            code: "trigger_cron_job_failed".to_string(),
                            message: e.to_string(),
                            detail: None,
                        },
                    },
                }
            }

            // ── Tasks ───────────────────────────────────────────────────────
            ReqMethod::TaskCreate {
                title,
                body,
                parent_id,
                project_id,
                working_dir,
                session_id,
                owner_session_id,
                caller_session_id,
                source,
                start,
            } => {
                let input = crate::tasks::NewTask {
                    title,
                    body: body.unwrap_or_default(),
                    source,
                    parent_id: parent_id.map(crate::types::TaskId),
                    project_id: project_id.map(|id| crate::types::ProjectId::from(id.as_str())),
                    working_dir,
                    session_id: session_id.map(|id| crate::types::SessionId::from(id.as_str())),
                    owner_session_id: owner_session_id
                        .map(|id| id.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .map(|s| crate::types::SessionId::from(s.as_str())),
                    caller: crate::tasks::Caller::from_session(
                        caller_session_id.map(|id| crate::types::SessionId::from(id.as_str())),
                    ),
                    template: None,
                    start: start.unwrap_or(false),
                };
                match self.kernel.task_create(input).await {
                    Ok(task) => ok_body(task),
                    Err(e) => rpc_error("task_create_failed", e.to_string()),
                }
            }

            ReqMethod::TaskList {
                status,
                parent_id,
                session_id,
                active_only,
                limit,
            } => {
                let filter = crate::storage::TaskFilter {
                    status: match status {
                        Some(raw) => match crate::storage::TaskStatus::parse(&raw) {
                            Some(status) => Some(status),
                            None => {
                                return rpc_error(
                                    "task_list_failed",
                                    format!("unknown task status: {raw}"),
                                )
                            }
                        },
                        None => None,
                    },
                    parent_id: parent_id.map(crate::types::TaskId),
                    bound_to: session_id
                        .map(|id| crate::types::SessionId::from(id.as_str())),
                    active_only: active_only.unwrap_or(false),
                    limit: limit.unwrap_or(50),
                };
                match self.kernel.task_list(filter).await {
                    Ok(tasks) => ok_body(tasks),
                    Err(e) => rpc_error("task_list_failed", e.to_string()),
                }
            }

            ReqMethod::TaskCounts => match self.kernel.task_counts().await {
                Ok(counts) => ok_body(counts),
                Err(e) => rpc_error("task_counts_failed", e.to_string()),
            },

            ReqMethod::TaskShow { id } => {
                let id = crate::types::TaskId(id);
                match self.kernel.task_show(&id).await {
                    Ok(detail) => ok_body(detail),
                    Err(e) => rpc_error("task_show_failed", e.to_string()),
                }
            }

            ReqMethod::TaskComment {
                id,
                content,
                author,
                caller_session_id,
            } => {
                let caller = match parse_task_caller(caller_session_id, author, "task_comment_failed")
                {
                    Ok(caller) => caller,
                    Err(resp) => return resp,
                };
                let input = crate::tasks::CommentInput { body: content, caller };
                match self.kernel.task_comment(&crate::types::TaskId(id), input).await {
                    Ok(task) => ok_body(task),
                    Err(e) => rpc_error("task_comment_failed", e.to_string()),
                }
            }

            ReqMethod::TaskStatus {
                id,
                status,
                note,
                on,
                reason,
                by,
                caller_session_id,
            } => {
                let caller = match parse_task_caller(caller_session_id, by, "task_status_failed") {
                    Ok(caller) => caller,
                    Err(resp) => return resp,
                };
                let change =
                    match crate::tasks::StatusChange::parse(&status, note, on, reason) {
                        Ok(change) => change,
                        Err(message) => return rpc_error("task_status_failed", message),
                    };
                match self
                    .kernel
                    .task_status(&crate::types::TaskId(id), change, caller)
                    .await
                {
                    Ok(task) => ok_body(task),
                    Err(e) => rpc_error("task_status_failed", e.to_string()),
                }
            }

            ReqMethod::TaskUpdate {
                id,
                title,
                body,
                by,
                caller_session_id,
            } => {
                let caller = match parse_task_caller(caller_session_id, by, "task_update_failed") {
                    Ok(caller) => caller,
                    Err(resp) => return resp,
                };
                let edit = crate::tasks::TaskEdit { title, body };
                match self
                    .kernel
                    .task_update(&crate::types::TaskId(id), edit, caller)
                    .await
                {
                    Ok(task) => ok_body(task),
                    Err(e) => rpc_error("task_update_failed", e.to_string()),
                }
            }

            ReqMethod::TaskAssign {
                id,
                session_id,
                new_session,
                by,
                caller_session_id,
            } => {
                let caller = match parse_task_caller(caller_session_id, by, "task_assign_failed") {
                    Ok(caller) => caller,
                    Err(resp) => return resp,
                };
                let target = match (session_id, new_session.unwrap_or(false)) {
                    (Some(raw), false) => {
                        crate::tasks::AssignTarget::Session(crate::types::SessionId::from(
                            raw.as_str(),
                        ))
                    }
                    (None, true) => crate::tasks::AssignTarget::New,
                    _ => {
                        return rpc_error(
                            "task_assign_failed",
                            "pass exactly one of session_id / new_session".to_string(),
                        )
                    }
                };
                match self
                    .kernel
                    .task_assign(&crate::types::TaskId(id), target, caller)
                    .await
                {
                    Ok(task) => ok_body(task),
                    Err(e) => rpc_error("task_assign_failed", e.to_string()),
                }
            }

            ReqMethod::TaskSetOwner {
                id,
                owner_session_id,
                by,
                caller_session_id,
            } => {
                let caller = match parse_task_caller(
                    caller_session_id,
                    by,
                    "task_set_owner_failed",
                ) {
                    Ok(caller) => caller,
                    Err(resp) => return resp,
                };
                match self
                    .kernel
                    .task_set_owner(
                        &crate::types::TaskId(id),
                        owner_session_id
                            .map(|id| crate::types::SessionId::from(id.as_str().trim())),
                        caller,
                    )
                    .await
                {
                    Ok(task) => ok_body(task),
                    Err(e) => rpc_error("task_set_owner_failed", e.to_string()),
                }
            }

            ReqMethod::TaskCurrent { session_id } => {
                let session_id = crate::types::SessionId::from(session_id.as_str());
                match self.kernel.tasks().current(&session_id).await {
                    Ok(tasks) => ok_body(tasks),
                    Err(e) => rpc_error("task_current_failed", e.to_string()),
                }
            }

            // ── Usage ───────────────────────────────────────────────────────
            ReqMethod::GetUsageSummary { days } => {
                let days = days.unwrap_or(365);
                match self.kernel.get_usage_summary(days).await {
                    Ok(summary) => ok_body(summary),
                    Err(e) => RespBody::Err {
                        error: RpcError {
                            code: "get_usage_summary_failed".to_string(),
                            message: e.to_string(),
                            detail: None,
                        },
                    },
                }
            }
            ReqMethod::GetDailyUsage { days } => match self.kernel.get_daily_usage(days).await {
                Ok(daily) => ok_body(daily),
                Err(e) => RespBody::Err {
                    error: RpcError {
                        code: "get_daily_usage_failed".to_string(),
                        message: e.to_string(),
                        detail: None,
                    },
                },
            },
            ReqMethod::GetModelUsage { days } => match self.kernel.get_model_usage(days).await {
                Ok(usage) => ok_body(usage),
                Err(e) => RespBody::Err {
                    error: RpcError {
                        code: "get_model_usage_failed".to_string(),
                        message: e.to_string(),
                        detail: None,
                    },
                },
            },
            ReqMethod::GetModelUsageSince { start } => {
                match self.kernel.get_model_usage_since(start).await {
                    Ok(usage) => ok_body(usage),
                    Err(e) => RespBody::Err {
                        error: RpcError {
                            code: "get_model_usage_since_failed".to_string(),
                            message: e.to_string(),
                            detail: None,
                        },
                    },
                }
            }
            ReqMethod::GetUsageRecords { before_id, limit } => {
                match self
                    .kernel
                    .get_usage_records(before_id.as_deref(), limit)
                    .await
                {
                    Ok(records) => ok_body(records),
                    Err(e) => RespBody::Err {
                        error: RpcError {
                            code: "get_usage_records_failed".to_string(),
                            message: e.to_string(),
                            detail: None,
                        },
                    },
                }
            }

            // ── Channel ────────────────────────────────────────────────────
            ReqMethod::ListChannels => {
                let channels = self.kernel.list_channels();
                ok_body(channels)
            }
            ReqMethod::ChannelNewThread {
                channel,
                platform,
                chat_id,
                title,
                text,
            } => {
                // 闸必须在任何平台副作用（锚点/开帖消息）之前——受理后
                // 静默丢弃与孤儿卡同类（S1）。
                if !self.kernel.intake_open() {
                    return rpc_error(
                        "shutting_down",
                        "daemon is shutting down; please retry shortly",
                    );
                }
                rpc_body(
                    "channel_new_thread_failed",
                    match self.kernel.channel_manager() {
                        Some(hub) => {
                            hub.create_thread_in_chat(
                                &self.kernel,
                                channel.as_deref(),
                                platform
                                    .as_deref()
                                    .unwrap_or(crate::channels::DEFAULT_PLATFORM),
                                &chat_id,
                                title.as_deref(),
                                &text,
                            )
                            .await
                        }
                        None => Err(crate::types::KernelError::Config(
                            "no channels are running".to_string(),
                        )),
                    },
                )
            }

            ReqMethod::SetChannelWatch {
                channel,
                platform,
                chat_id,
                on,
            } => rpc_body(
                "set_channel_watch_failed",
                match self.kernel.channel_manager() {
                    Some(hub) => {
                        hub.rpc_set_channel_watch(
                            &self.kernel,
                            channel.as_deref(),
                            platform
                                .as_deref()
                                .unwrap_or(crate::channels::DEFAULT_PLATFORM),
                            &chat_id,
                            on,
                        )
                        .await
                    }
                    None => Err(crate::types::KernelError::Config(
                        "no channels are running".to_string(),
                    )),
                },
            ),

            // ── Model ──────────────────────────────────────────────────────
            ReqMethod::ListModels => {
                rpc_body("list_models_failed", self.kernel.list_models().await)
            }
            ReqMethod::GetSessionModel { session_id } => {
                let sid = SessionId::from(session_id);
                let key = self.kernel.get_session_model(&sid).await;
                ok_body(key)
            }
            ReqMethod::SetSessionModel { session_id, key } => {
                let sid = SessionId::from(session_id);
                rpc_body(
                    "set_session_model_failed",
                    self.kernel.set_session_model(&sid, &key).await,
                )
            }
            ReqMethod::GetSessionContextWindow { session_id } => {
                let sid = SessionId::from(session_id);
                rpc_body(
                    "get_session_context_window_failed",
                    self.kernel.get_session_context_window(&sid).await,
                )
            }
            ReqMethod::SetSessionContextWindow { session_id, tokens } => {
                let sid = SessionId::from(session_id);
                rpc_body(
                    "set_session_context_window_failed",
                    self.kernel
                        .set_session_context_window(&sid, tokens)
                        .await
                        .map(|()| serde_json::Value::Null),
                )
            }

            // ── Agent Template ─────────────────────────────────────────────
            ReqMethod::ListAgentTemplates { session_id } => rpc_body(
                "list_agent_templates_failed",
                self.kernel
                    .list_agent_templates(session_id.map(SessionId::from).as_ref())
                    .await,
            ),
            ReqMethod::SaveAgentTemplate {
                session_id,
                scope,
                name,
                body,
            } => rpc_body(
                "save_agent_template_failed",
                self.kernel
                    .save_agent_template(
                        session_id.map(SessionId::from).as_ref(),
                        scope,
                        &name,
                        &body,
                    )
                    .await
                    .map(|()| serde_json::Value::Null),
            ),
            ReqMethod::DeleteAgentTemplate {
                session_id,
                scope,
                name,
            } => rpc_body(
                "delete_agent_template_failed",
                self.kernel
                    .delete_agent_template(session_id.map(SessionId::from).as_ref(), scope, &name)
                    .await
                    .map(|()| serde_json::Value::Null),
            ),

            ReqMethod::Hello => ok_body(ProtoResponse {
                proto: crate::wire::WIRE_PROTOCOL_VERSION,
                min_proto: crate::wire::WIRE_MIN_COMPATIBLE_VERSION,
                instance_id: &self.instance_id,
                version: env!("CARGO_PKG_VERSION"),
            }),
        }
    }

    /// Spawn the per-connection event-forwarding task for one session.
    ///
    /// Replays buffered history first, then switches to real-time push.
    /// Events that arrive while the replay is running are deduplicated
    /// against the already-sent history.
    fn spawn_subscription(
        &self,
        session_id: String,
        after_event_id: Option<EventId>,
        send_tx: mpsc::Sender<WireMsg>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        use tokio::sync::broadcast::error::RecvError;

        let sid = SessionId::from(session_id.clone());
        // Register the real-time receiver *before* reading the buffer so
        // events arriving during replay are queued rather than lost.
        let mut rt_rx = self.session_subscribers.subscribe(&sid);
        let event_buffer = Arc::clone(&self.event_buffer);

        tokio::spawn(async move {
            // Forward one envelope; returns false when the connection is gone.
            let forward = |envelope| match send_tx.try_send(WireMsg::Event(envelope)) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(%session_id, "outbound channel full, dropping event");
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            };

            // 1. Replay buffered history.
            let mut seen = std::collections::HashSet::<EventId>::new();
            for envelope in event_buffer.get_after(&sid, after_event_id.as_ref()) {
                seen.insert(envelope.event_id.clone());
                if !forward(envelope) {
                    return;
                }
            }

            // 2. Drain events that arrived during the replay, deduplicated
            //    against the already-sent history.
            while let Ok(envelope) = rt_rx.try_recv() {
                if seen.insert(envelope.event_id.clone()) && !forward(envelope) {
                    return;
                }
            }
            drop(seen);

            // 3. Real-time loop. No deduplication needed here because the
            //    global forwarder pushes each event exactly once.
            loop {
                let envelope = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    result = rt_rx.recv() => match result {
                        Ok(e) => e,
                        // The receiver auto-resumes from the oldest retained
                        // event; keep the subscription alive and only log the
                        // gap instead of silently going dark.
                        Err(RecvError::Lagged(n)) => {
                            tracing::warn!(%session_id, dropped = n, "event subscriber lagged");
                            continue;
                        }
                        Err(RecvError::Closed) => break,
                    },
                };
                if !forward(envelope) {
                    break;
                }
            }
        })
    }

    /// Drop all server-side per-session state (replay buffer + fan-out channel).
    pub(crate) fn cleanup_session(&self, sid: &SessionId) {
        self.event_buffer.remove(sid);
        self.session_subscribers.remove_session(sid);
    }

    /// Forward the cross-session live stream to this connection (real-time
    /// only — no replay, see `ReqMethod::SubscribeAll`).
    fn spawn_all_subscription(
        &self,
        send_tx: mpsc::Sender<WireMsg>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        use tokio::sync::broadcast::error::RecvError;

        let mut rx = self.all_subscribers.subscribe();
        tokio::spawn(async move {
            loop {
                let envelope = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    result = rx.recv() => match result {
                        Ok(e) => e,
                        // The receiver auto-resumes from the oldest retained
                        // event; keep the subscription alive and only log the
                        // gap instead of silently going dark.
                        Err(RecvError::Lagged(n)) => {
                            tracing::warn!(dropped = n, "all-events subscriber lagged");
                            continue;
                        }
                        Err(RecvError::Closed) => break,
                    },
                };
                match send_tx.try_send(WireMsg::Event(envelope)) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        tracing::warn!("outbound channel full, dropping all-events envelope");
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        })
    }
}

async fn dispatch_command(
    kernel: &Kernel,
    sid: &SessionId,
    cmd: crate::event::Command,
) -> Result<serde_json::Value> {
    use crate::event::Command;
    match cmd {
        Command::Cancel => {
            kernel.cancel(sid);
            Ok(serde_json::Value::Null)
        }
        Command::Response {
            req_id,
            approved,
            remember,
        } => {
            kernel.send_permission_response(sid, &req_id, approved, remember)?;
            Ok(serde_json::Value::Null)
        }
        Command::AskUserResponse { req_id, answers } => {
            let response = crate::tools::AskUserResponse {
                answers: answers.into_iter().collect(),
            };
            kernel.send_ask_user_response(sid, &req_id, response)?;
            Ok(serde_json::Value::Null)
        }
        Command::SetLevel(level) => {
            kernel.set_permission_level(sid, level).await?;
            Ok(serde_json::Value::Null)
        }
        Command::Compact => {
            kernel.compact_session(sid)?;
            Ok(serde_json::Value::Null)
        }
        Command::Rewind { message_id, target } => {
            kernel.rewind_session(sid, message_id, target).await?;
            Ok(serde_json::Value::Null)
        }
        Command::Steer { content } => {
            kernel.send_steer(sid, content).await;
            Ok(serde_json::Value::Null)
        }
        Command::Continue => {
            kernel.send_continue(sid);
            Ok(serde_json::Value::Null)
        }
    }
}

/// Serialize a value into `ResponseBody::Ok`, handling serialization errors.
fn ok_body<T: serde::Serialize>(val: T) -> RespBody {
    match serde_json::to_value(val) {
        Ok(v) => RespBody::Ok { result: v },
        Err(e) => RespBody::Err {
            error: RpcError {
                code: "serialize_error".to_string(),
                message: e.to_string(),
                detail: None,
            },
        },
    }
}

#[derive(serde::Serialize)]
struct JobIdResponse {
    job_id: String,
}

#[derive(serde::Serialize)]
struct ProtoResponse<'a> {
    proto: u32,
    /// Oldest client wire protocol this daemon interoperates with.
    /// Absent in older daemons; clients fall back to `proto`, which
    /// reproduces their exact-match behaviour.
    min_proto: u32,
    instance_id: &'a str,
    /// Daemon's yomi version. Added after wire v29 as a backward-compatible
    /// field: old clients ignore it, new clients treat its absence (older
    /// daemons) as "unknown".
    version: &'static str,
}

fn rpc_error(code: &str, message: impl Into<String>) -> RespBody {
    RespBody::Err {
        error: RpcError {
            code: code.to_string(),
            message: message.into(),
            detail: None,
        },
    }
}

/// 任务写入口的调用方：会话 id 交服务层校验，显式传的 `author`/`by`
/// 作为未传会话时的回退身份（只接受 `human` / `agent`，拒绝 `system`——
/// `System` 是内核自己的账本作者，外部不能伪造）。
fn parse_task_caller(
    caller_session_id: Option<String>,
    author: Option<String>,
    code: &str,
) -> std::result::Result<crate::tasks::Caller, RespBody> {
    let fallback_author = match author {
        Some(raw) => match crate::storage::LogAuthor::parse(&raw) {
            Some(
                author @ (crate::storage::LogAuthor::Human | crate::storage::LogAuthor::Agent),
            ) => Some(author),
            _ => {
                return Err(rpc_error(
                    code,
                    format!("unknown author: {raw} (human / agent)"),
                ))
            }
        },
        None => None,
    };
    Ok(crate::tasks::Caller {
        session_id: caller_session_id.and_then(|id| {
            let trimmed = id.trim();
            (!trimmed.is_empty()).then(|| crate::types::SessionId::from(trimmed))
        }),
        fallback_author,
    })
}

/// fs_* 方法的响应包装：错误码来自 `FsError::code()`（客户端按类处理），
/// 与 `rpc_body` 的 `default_code` 兜底策略不同，这里每个错误自带类别。
fn fs_body<T: serde::Serialize>(
    result: std::result::Result<T, crate::utils::fs_ops::FsError>,
) -> RespBody {
    match result {
        Ok(val) => ok_body(val),
        Err(e) => RespBody::Err {
            error: RpcError {
                code: e.code().to_string(),
                message: e.to_string(),
                detail: None,
            },
        },
    }
}

fn rpc_body<T: serde::Serialize>(default_code: &str, result: crate::types::Result<T>) -> RespBody {
    match result {
        Ok(val) => ok_body(val),
        Err(e) => {
            let (code, detail) = match &e {
                crate::types::KernelError::Session(ref se) => (
                    "session_error",
                    Some(serde_json::to_value(se).expect("SessionError serializes")),
                ),
                _ => (default_code, None),
            };
            RespBody::Err {
                error: RpcError {
                    code: code.to_string(),
                    message: e.to_string(),
                    detail,
                },
            }
        }
    }
}

#[cfg(test)]
#[path = "dispatcher_test.rs"]
mod tests;
