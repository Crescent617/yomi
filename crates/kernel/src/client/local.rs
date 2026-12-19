//! Local (in-process) `KernelApi` implementation: thin async wrappers
//! delegating to `Kernel`'s inherent methods. The inherent methods hold
//! the real logic (they are called directly by server-side RPC handlers);
//! this bridge only adapts them to the trait's async/`Result` shape.
//!
//! Note: `Self::foo(self, ...)` resolves to the *inherent* method on
//! `Kernel`, not this trait method — inherent items take precedence in
//! name resolution, so there is no recursion.

use super::{KernelApi, PaginatedSessions, SessionJsonlChunk};
use crate::checkpoint::RewindTarget;
use crate::kernel::{CreateSessionInput, Kernel};
use crate::notification::Notification;
use crate::permission::Level;
use crate::storage::session::SessionListScope;
use crate::types::{ContentBlock, KernelError, MessageId, Project, ProjectId, Result, SessionId};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};

#[async_trait]
impl KernelApi for Kernel {
    async fn stop(&self) {
        Self::stop(self).await;
    }

    async fn is_connected(&self) -> bool {
        true
    }

    async fn get_config(&self) -> Result<crate::config::KernelConfig> {
        // 与 daemon 路径同源：store.path() 才是这个内核的配置文件。
        crate::config::Config::get_kernel_config_from(self.config_store().path())
    }

    async fn set_config(&self, content: String) -> Result<()> {
        self.config_store().set_config_guarded(&content).await
    }

    async fn restart(&self) -> Result<()> {
        Err(KernelError::config(
            "restart is only available through a daemon server",
        ))
    }

    async fn reload(&self) -> Result<serde_json::Value> {
        Self::reload_config(self).await
    }

    async fn config_status(&self) -> Result<crate::config::StatusReport> {
        Ok(Self::config_status(self))
    }

    async fn read_file(
        &self,
        source: crate::utils::file_read::FileSource,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<crate::utils::file_read::FileBytes> {
        crate::utils::file_read::read_file(&source, &self.data_dir().await, offset, limit).await
    }

    async fn fs_list_dir(&self, path: Option<String>) -> Result<crate::utils::fs_ops::DirListing> {
        crate::utils::fs_ops::list_dir(path.as_deref())
            .await
            .map_err(crate::types::KernelError::from)
    }

    async fn fs_stat(&self, path: String) -> Result<crate::utils::fs_ops::FsStat> {
        crate::utils::fs_ops::stat(&path)
            .await
            .map_err(crate::types::KernelError::from)
    }

    async fn fs_read_file(
        &self,
        path: String,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<crate::utils::file_read::FileBytes> {
        crate::utils::fs_ops::read_file(&path, offset, limit)
            .await
            .map_err(crate::types::KernelError::from)
    }

    async fn fs_write_file(
        &self,
        path: String,
        data_base64: String,
        create_dirs: bool,
        expected_mtime_ms: Option<u64>,
    ) -> Result<crate::utils::fs_ops::WriteOutcome> {
        crate::utils::fs_ops::write_file(&path, &data_base64, create_dirs, expected_mtime_ms)
            .await
            .map_err(crate::types::KernelError::from)
    }

    async fn fs_create_dir(&self, path: String, recursive: bool) -> Result<String> {
        crate::utils::fs_ops::create_dir(&path, recursive)
            .await
            .map_err(crate::types::KernelError::from)
    }

    async fn list_projects(&self) -> Result<Vec<Project>> {
        Self::list_projects(self).await
    }

    async fn create_project(
        &self,
        dir: std::path::PathBuf,
        name: Option<String>,
        instruction: Option<String>,
    ) -> Result<Project> {
        Self::create_project(self, dir, name, instruction).await
    }

    async fn get_project(&self, id: &ProjectId) -> Result<Option<Project>> {
        Self::get_project(self, id).await
    }

    async fn update_project(
        &self,
        id: &ProjectId,
        name: Option<String>,
        instruction: Option<String>,
    ) -> Result<()> {
        Self::update_project(self, id, name, instruction).await
    }

    async fn delete_project(&self, id: &ProjectId) -> Result<crate::storage::GcReport> {
        Self::delete_project(self, id).await
    }

    async fn create_session(&self, input: CreateSessionInput) -> Result<SessionId> {
        Self::create_session(self, input).await
    }

    async fn restore_session(&self, id: &SessionId) -> Result<SessionId> {
        Self::restore_session(self, id).await
    }

    async fn fork_session(
        &self,
        parent: &SessionId,
        auto_approve_level: Level,
    ) -> Result<SessionId> {
        Self::fork_session(self, parent, auto_approve_level).await
    }

    async fn send_message(&self, session_id: &SessionId, blocks: Vec<ContentBlock>) -> Result<()> {
        Self::send_message(self, session_id, blocks).await
    }

    async fn btw(
        &self,
        session_id: &SessionId,
        question: String,
        request_id: Option<String>,
    ) -> Result<crate::types::BtwId> {
        Self::btw(self, session_id, question, request_id).await
    }

    async fn cancel(&self, session_id: &SessionId) -> Result<()> {
        Self::cancel(self, session_id);
        Ok(())
    }

    async fn send_permission_response(
        &self,
        session_id: &SessionId,
        req_id: &str,
        approved: bool,
        _remember: bool,
    ) -> Result<()> {
        Self::send_permission_response(self, session_id, req_id, approved, _remember)
    }

    async fn set_permission_level(&self, session_id: &SessionId, level: Level) -> Result<()> {
        Self::set_permission_level(self, session_id, level).await
    }

    async fn compact_session(&self, session_id: &SessionId) -> Result<()> {
        Self::compact_session(self, session_id)
    }

    async fn rewind_session(
        &self,
        session_id: &SessionId,
        message_id: MessageId,
        target: RewindTarget,
    ) -> Result<()> {
        Self::rewind_session(self, session_id, message_id, target).await
    }

    async fn rename_session(&self, session_id: &SessionId, title: String) -> Result<()> {
        Self::rename_session(self, session_id, title).await
    }

    async fn pin_session(&self, session_id: &SessionId, emoji: Option<String>) -> Result<()> {
        Self::pin_session(self, session_id, emoji).await
    }

    async fn unpin_session(&self, session_id: &SessionId) -> Result<()> {
        Self::unpin_session(self, session_id).await
    }

    async fn set_pinned_session_emoji(
        &self,
        session_id: &SessionId,
        emoji: Option<String>,
    ) -> Result<()> {
        Self::set_pinned_session_emoji(self, session_id, emoji).await
    }

    async fn list_pinned_sessions(
        &self,
    ) -> Result<Vec<crate::storage::pinned_session::PinnedSessionDetail>> {
        Self::list_pinned_sessions(self).await
    }

    async fn add_favorite(
        &self,
        input: crate::storage::AddFavoriteInput,
    ) -> Result<crate::storage::FavoriteAnswer> {
        Self::add_favorite(self, input).await
    }

    async fn remove_favorite(&self, id: &str) -> Result<()> {
        Self::remove_favorite(self, id).await
    }

    async fn remove_favorite_by_message(
        &self,
        session_id: &SessionId,
        message_id: &MessageId,
    ) -> Result<()> {
        Self::remove_favorite_by_message(self, session_id, message_id).await
    }

    async fn list_favorites(
        &self,
        query: Option<String>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::storage::FavoriteAnswer>> {
        Self::list_favorites(self, query, limit, offset).await
    }

    async fn update_favorite_note(&self, id: &str, note: Option<String>) -> Result<()> {
        Self::update_favorite_note(self, id, note).await
    }

    async fn delete_session(&self, session_id: &SessionId) -> Result<()> {
        Self::delete_session(self, session_id).await
    }

    async fn clear_session(&self, session_id: &SessionId) -> Result<()> {
        Self::clear_session(self, session_id)
    }

    async fn mailbox_snapshot(
        &self,
        session_id: &SessionId,
    ) -> Result<crate::comms::MailboxSnapshot> {
        Ok(Self::mailbox_snapshot(self, session_id).await)
    }

    async fn remove_mailbox_item(&self, session_id: &SessionId, item_id: &str) -> Result<bool> {
        Ok(Self::remove_mailbox_item(self, session_id, item_id).await)
    }

    async fn steer_mailbox_item(&self, session_id: &SessionId, item_id: &str) -> Result<bool> {
        Ok(Self::steer_mailbox_item(self, session_id, item_id).await)
    }

    async fn clear_mailbox(
        &self,
        session_id: &SessionId,
        scope: crate::comms::MailboxScope,
    ) -> Result<usize> {
        Ok(Self::clear_mailbox(self, session_id, scope).await)
    }

    async fn list_messages(
        &self,
        session_id: &SessionId,
        before: Option<&str>,
        limit: Option<usize>,
    ) -> Result<crate::client::PaginatedMessages> {
        match (before, limit) {
            (None, None) => {
                let messages = Kernel::list_messages(self, session_id).await?;
                Ok(crate::client::PaginatedMessages {
                    messages,
                    next_cursor: None,
                })
            }
            _ => Self::list_messages_window(self, session_id, before, limit).await,
        }
    }

    async fn get_session(&self, session_id: &SessionId) -> Result<crate::types::SessionResponse> {
        Ok(Self::get_session(self, session_id).await?)
    }

    async fn get_session_rules(
        &self,
        session_id: &SessionId,
    ) -> Result<crate::types::SessionRulesResponse> {
        Self::get_session_rules(self, session_id).await
    }

    async fn read_session_jsonl(
        &self,
        session_id: &SessionId,
        before_offset: Option<u64>,
        after_offset: Option<u64>,
    ) -> Result<SessionJsonlChunk> {
        Self::read_session_jsonl(self, session_id, before_offset, after_offset).await
    }

    async fn subscribe_session_events(
        &self,
        session_id: &SessionId,
        _after_event_id: Option<crate::types::EventId>,
    ) -> Result<crate::comms::EventBusSubscriber> {
        Ok(Self::subscribe_session_events(self, session_id))
    }

    async fn subscribe_all_events(&self) -> Result<crate::comms::EventBusSubscriber> {
        // Same Internal filter as `subscribe_session_events` — internal
        // events never leave the kernel.
        Ok(Self::event_bus(self)
            .expect("event_bus must be configured")
            .subscribe_all_filtered(|envelope| {
                !matches!(envelope.event, crate::event::Event::Internal(_))
            }))
    }

    async fn list_sessions(
        &self,
        project_id: Option<&ProjectId>,
        scope: SessionListScope,
        origins: Option<&[crate::storage::SessionOrigin]>,
        before: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<PaginatedSessions> {
        Self::list_sessions(self, project_id, scope, origins, before, limit).await
    }

    async fn list_running_sessions(&self) -> Result<Vec<crate::types::RunningSessionResponse>> {
        Self::list_running_sessions(self).await
    }

    async fn list_subagents(
        &self,
        parent_session_id: &SessionId,
    ) -> Result<Vec<crate::types::SubagentResponse>> {
        Self::list_subagents(self, parent_session_id).await
    }

    async fn get_checkpoints(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<crate::checkpoint::Checkpoint>> {
        Self::get_checkpoints(self, session_id).await
    }

    async fn get_todos(&self, session_id: &SessionId) -> Result<Option<String>> {
        Self::get_todos(self, session_id).await
    }

    async fn send_ask_user_response(
        &self,
        session_id: &SessionId,
        req_id: &str,
        response: crate::tools::AskUserResponse,
    ) -> Result<()> {
        Self::send_ask_user_response(self, session_id, req_id, response)
    }

    async fn send_steer(&self, session_id: &SessionId, content: Vec<ContentBlock>) -> Result<()> {
        Self::send_steer(self, session_id, content).await;
        Ok(())
    }

    async fn send_continue(&self, session_id: &SessionId) -> Result<()> {
        Self::send_continue(self, session_id);
        Ok(())
    }

    async fn list_session_skills(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<Arc<crate::skill::Skill>>> {
        Self::list_session_skills(self, session_id).await
    }

    async fn subscribe_notifications(&self) -> Result<mpsc::Receiver<Notification>> {
        let mut rx = self.notification_bus().subscribe();
        let (tx, mpsc_rx) = mpsc::channel(256);
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(noti) => {
                        if tx.send(noti).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("Notification subscriber lagged, dropped {n} messages");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Ok(mpsc_rx)
    }

    async fn get_usage_summary(&self, days: i64) -> Result<crate::storage::usage::UsageSummary> {
        Self::get_usage_summary(self, days).await
    }

    async fn get_daily_usage(&self, days: i64) -> Result<Vec<crate::storage::usage::DailyUsage>> {
        Self::get_daily_usage(self, days).await
    }

    async fn get_model_usage(&self, days: i64) -> Result<Vec<crate::storage::usage::ModelUsage>> {
        Self::get_model_usage(self, days).await
    }

    async fn get_model_usage_since(
        &self,
        start: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<crate::storage::usage::ModelUsage>> {
        Self::get_model_usage_since(self, start).await
    }

    async fn get_usage_records(
        &self,
        before_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<crate::storage::usage::UsageRecord>> {
        Self::get_usage_records(self, before_id, limit).await
    }

    async fn create_cron_job(
        &self,
        input: crate::cron::CreateCronJobInput,
    ) -> Result<crate::cron::CronJobId> {
        Self::create_cron_job(self, input).await
    }

    async fn list_cron_jobs(
        &self,
        status: Option<crate::cron::CronJobStatus>,
        limit: usize,
    ) -> Result<Vec<crate::cron::CronJob>> {
        Self::list_cron_jobs(self, status, limit).await
    }

    async fn get_cron_job(
        &self,
        id: &crate::cron::CronJobId,
    ) -> Result<Option<crate::cron::CronJob>> {
        Self::get_cron_job(self, id).await
    }

    async fn update_cron_job(
        &self,
        id: &crate::cron::CronJobId,
        input: crate::cron::UpdateCronJobInput,
    ) -> Result<bool> {
        Self::update_cron_job(self, id, input).await
    }

    async fn delete_cron_job(&self, id: &crate::cron::CronJobId) -> Result<bool> {
        Self::delete_cron_job(self, id).await
    }

    async fn trigger_cron_job(&self, id: &crate::cron::CronJobId) -> Result<()> {
        Self::trigger_cron_job(self, id).await
    }

    async fn extension_install(&self, source: String) -> Result<crate::extension::InstallReport> {
        Self::extension_install(self, source).await
    }

    async fn extension_list(&self) -> Result<Vec<crate::extension::ExtensionInfo>> {
        Self::extension_list(self).await
    }

    async fn extension_remove(&self, name: String) -> Result<crate::extension::RemoveReport> {
        Self::extension_remove(self, name).await
    }

    async fn mcp_list(&self) -> Result<crate::wire::mcp::McpListResult> {
        Self::mcp_list_rpc(self).await
    }

    async fn mcp_test(&self, name: String) -> Result<crate::wire::mcp::McpServerTestReport> {
        Self::mcp_test_rpc(self, name).await
    }

    async fn mcp_reconnect(
        &self,
        name: Option<String>,
    ) -> Result<crate::wire::mcp::McpListResult> {
        Self::mcp_reconnect_rpc(self, name).await
    }

    async fn mcp_reload(&self) -> Result<crate::wire::mcp::McpListResult> {
        Self::mcp_reload_rpc(self).await
    }

    async fn preview_system_prompt(
        &self,
        working_dir: Option<String>,
        session_id: Option<String>,
        chat_id: Option<String>,
    ) -> Result<String> {
        Self::preview_system_prompt(self, working_dir, session_id, chat_id).await
    }

    async fn channel_connect_begin(
        &self,
        platform: String,
        domain: Option<String>,
    ) -> Result<crate::channels::connect::ConnectBegin> {
        self.connect_sessions
            .begin(&platform, domain.as_deref())
            .await
    }

    async fn channel_connect_poll(
        &self,
        connect_id: String,
        verify_code: Option<String>,
    ) -> Result<crate::channels::connect::ConnectPoll> {
        self.connect_sessions
            .poll(&connect_id, verify_code.as_deref())
            .await
    }

    async fn channel_connect_cancel(&self, connect_id: String) -> Result<()> {
        self.connect_sessions.cancel(&connect_id).await;
        Ok(())
    }

    async fn channel_new_thread(
        &self,
        channel: Option<String>,
        platform: Option<String>,
        chat_id: String,
        title: Option<String>,
        text: String,
    ) -> Result<serde_json::Value> {
        let hub = self.channel_manager().ok_or_else(|| {
            crate::types::KernelError::Config("no channels are running".to_string())
        })?;
        hub.create_thread_in_chat(
            self,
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

    async fn set_channel_watch(
        &self,
        channel: Option<String>,
        platform: Option<String>,
        chat_id: String,
        on: Option<bool>,
    ) -> Result<serde_json::Value> {
        let hub = self.channel_manager().ok_or_else(|| {
            crate::types::KernelError::Config("no channels are running".to_string())
        })?;
        let status = hub
            .rpc_set_channel_watch(
                self,
                channel.as_deref(),
                platform
                    .as_deref()
                    .unwrap_or(crate::channels::DEFAULT_PLATFORM),
                &chat_id,
                on,
            )
            .await?;
        Ok(serde_json::to_value(status)?)
    }

    async fn subscribe_channel_events(
        &self,
        channel: Option<String>,
        raw: bool,
    ) -> Result<mpsc::Receiver<crate::channels::ChannelWireEvent>> {
        let hub = self.channel_manager().ok_or_else(|| {
            crate::types::KernelError::Config("no channels are running".to_string())
        })?;
        let mut rx = hub.subscribe_events();
        let raw_guard = crate::channels::RawEventGuard::new(hub.raw_event_subscribers(), raw);
        let (tx, mpsc_rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let _raw_guard = raw_guard;
            loop {
                let ev = tokio::select! {
                    biased;
                    () = tx.closed() => break,
                    ev = rx.recv() => match ev {
                        Ok(ev) => ev,
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(dropped = n, "channel-event subscriber lagged");
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                };
                if ev.matches(channel.as_deref(), raw) && tx.send(ev).await.is_err() {
                    break;
                }
            }
        });
        Ok(mpsc_rx)
    }

    async fn resolve_channel_session(
        &self,
        req: crate::channels::ResolveChannelSessionRequest,
    ) -> Result<crate::channels::ResolvedChannelSession> {
        let hub = self.channel_manager().ok_or_else(|| {
            crate::types::KernelError::Config("no channels are running".to_string())
        })?;
        hub.resolve_channel_session(self, req).await
    }

    async fn list_models(&self) -> Result<Vec<crate::kernel::ModelInfo>> {
        Self::list_models(self).await
    }

    async fn get_session_model(&self, session_id: &SessionId) -> Result<String> {
        Ok(Self::get_session_model(self, session_id).await)
    }

    async fn set_session_model(&self, session_id: &SessionId, key: &str) -> Result<Option<String>> {
        Self::set_session_model(self, session_id, key).await
    }

    async fn get_session_context_window(
        &self,
        session_id: &SessionId,
    ) -> Result<crate::kernel::ContextWindowInfo> {
        Self::get_session_context_window(self, session_id).await
    }

    async fn set_session_context_window(
        &self,
        session_id: &SessionId,
        tokens: Option<u32>,
    ) -> Result<()> {
        Self::set_session_context_window(self, session_id, tokens).await
    }

    async fn list_agent_templates(
        &self,
        session_id: Option<&SessionId>,
    ) -> Result<Vec<crate::agent_tmpl::AgentTemplate>> {
        Self::list_agent_templates(self, session_id).await
    }

    async fn save_agent_template(
        &self,
        session_id: Option<&SessionId>,
        scope: crate::agent_tmpl::TemplateScope,
        name: &str,
        body: &str,
    ) -> Result<()> {
        Self::save_agent_template(self, session_id, scope, name, body).await
    }

    async fn delete_agent_template(
        &self,
        session_id: Option<&SessionId>,
        scope: crate::agent_tmpl::TemplateScope,
        name: &str,
    ) -> Result<()> {
        Self::delete_agent_template(self, session_id, scope, name).await
    }

    // ── Tasks ────────────────────────────────────────────────────────────

    async fn task_create(&self, input: crate::tasks::NewTask) -> Result<crate::storage::Task> {
        // 固有方法优先，直接转发。
        Kernel::task_create(self, input).await
    }

    async fn task_list(
        &self,
        filter: crate::storage::TaskFilter,
    ) -> Result<Vec<crate::tasks::TaskSummary>> {
        Kernel::task_list(self, filter).await
    }

    async fn task_show(&self, id: &crate::types::TaskId) -> Result<crate::tasks::TaskDetail> {
        Kernel::task_show(self, id).await
    }

    async fn task_counts(&self) -> Result<crate::storage::TaskCounts> {
        Kernel::task_counts(self).await
    }

    async fn task_comment(
        &self,
        id: &crate::types::TaskId,
        input: crate::tasks::CommentInput,
    ) -> Result<crate::storage::Task> {
        Kernel::task_comment(self, id, input).await
    }

    async fn task_status(
        &self,
        id: &crate::types::TaskId,
        change: crate::tasks::StatusChange,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task> {
        Kernel::task_status(self, id, change, caller).await
    }

    async fn task_update(
        &self,
        id: &crate::types::TaskId,
        edit: crate::tasks::TaskEdit,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task> {
        Kernel::task_update(self, id, edit, caller).await
    }

    async fn task_assign(
        &self,
        id: &crate::types::TaskId,
        target: crate::tasks::AssignTarget,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task> {
        Kernel::task_assign(self, id, target, caller).await
    }

    async fn task_set_owner(
        &self,
        id: &crate::types::TaskId,
        owner_session_id: Option<crate::types::SessionId>,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task> {
        Kernel::task_set_owner(self, id, owner_session_id, caller).await
    }

    async fn tasks_of_session(
        &self,
        session_id: &crate::types::SessionId,
    ) -> Result<Option<crate::client::SessionTasks>> {
        self.tasks().current(session_id).await
    }
}
