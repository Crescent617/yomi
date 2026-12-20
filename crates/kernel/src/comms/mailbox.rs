use std::collections::VecDeque;
use std::fmt;
use tokio::sync::Mutex;
use tokio::sync::Notify;

use crate::agent::AgentInput;
use crate::types::{ContentBlock, InputOrigin, MailboxItemId, TaskId};

/// 与 Agent 1:1 绑定的收件箱：steer 高优先级，在 Streaming 前批量消费；
/// normal 普通消息，Idle 时逐条消费。旁问（btw）不经这里——它由
/// conductor 直接应答（只读公共源的快照旁路，见 `kernel::btw`），
/// 与 agent 的输入流结构性隔离。
pub struct Mailbox {
    steer: Mutex<VecDeque<MailboxEntry>>,
    normal: Mutex<VecDeque<MailboxEntry>>,
    notify: Notify,
}

/// 一条 pending 条目：push 时发放 id（ULID，天然不重用），供管理面寻址。
pub struct MailboxEntry {
    pub id: MailboxItemId,
    pub enqueued_at: chrono::DateTime<chrono::Utc>,
    pub input: AgentInput,
}

impl MailboxEntry {
    fn new(input: AgentInput) -> Self {
        Self {
            id: MailboxItemId::new(),
            enqueued_at: chrono::Utc::now(),
            input,
        }
    }
}

/// steer 拉取时机：空闲起新轮，或并入正在跑的一轮。
#[derive(Clone, Copy)]
enum SteerMode<'a> {
    StartTurn,
    DuringTurn(Option<&'a InputOrigin>),
}

/// 轮次进行中（含 `sleep` 工具订阅唤醒判定）当前轮能否消费这条 steer：
/// 无来源 steer（人类插话、后台 shell 结果等）总是可消费；带 `origin` 的 steer
/// 只在 `same_source` 匹配当前轮来源时可消费。异任务 `Task` 与 `TaskNotice`
/// 不可消费——既不注入当前轮，也不应提前唤醒 `sleep`。
pub fn steer_accepted_during_turn(
    entry_origin: Option<&InputOrigin>,
    current: Option<&InputOrigin>,
) -> bool {
    entry_origin.is_none_or(|o| current.is_some_and(|c| c.same_source(o)))
}

fn is_task_input(input: &AgentInput, task_id: TaskId) -> bool {
    let origin = match input {
        AgentInput::User { origin, .. } | AgentInput::Steer { origin, .. } => origin,
        _ => return false,
    };
    matches!(origin, Some(InputOrigin::Task { task_id: tid, .. }) if *tid == task_id)
}

/// 管理面暴露的条目类别：steer（优先队列）/ queue（normal 里的用户消息）。
/// 控制输入（Compact/Rewind/Clear/Continue/Shutdown）留在内部，不出现在快照里。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailboxItemKind {
    Steer,
    Queue,
}

/// 快照里的单条 pending 项（wire payload；预览在入队内容里截取）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MailboxItem {
    pub id: MailboxItemId,
    pub kind: MailboxItemKind,
    /// 展示用预览（用户正文拍平 + ≤80 字符，不含身份头、上下文块与图片衍生提示）。
    pub preview: String,
    /// 用户正文全文（不含身份头、上下文块与图片衍生提示，供前端"编辑后重发"）；非文本消息为 None。
    pub text: Option<String>,
    /// 是否含非文本块（图片等附件）——面板显示 📎 用。default：兼容
    /// 还没有该字段的旧 daemon。
    #[serde(default)]
    pub has_image: bool,
    pub blocks_len: usize,
    pub enqueued_at: chrono::DateTime<chrono::Utc>,
}

/// `clear_mailbox` 的范围。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MailboxScope {
    Steer,
    Queue,
    All,
}

/// 双队列快照：steer + queue（用户消息），均按 FIFO。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MailboxSnapshot {
    pub steer: Vec<MailboxItem>,
    pub queue: Vec<MailboxItem>,
}

/// 管理面预览与用户正文：取末尾的非图片衍生 Text 块（hub 把引用/历史上下文块排在用户
/// 正文之前；图片路径标注、`[image unavailable]`、下载失败与省略提示都是模型上下文装饰，
/// 不是用户敲的正文），并剥掉适配器身份头首行。只用于快照，不影响模型输入。
fn texts_of(blocks: &[ContentBlock]) -> (String, Option<String>, usize) {
    let mut last_text: Option<&str> = None;
    let mut prev_was_image = false;
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            if !(prev_was_image && crate::utils::asset::is_image_annotation(text))
                && !is_image_notice_text(text)
            {
                last_text = Some(text.as_str());
            }
        }
        prev_was_image = matches!(block, ContentBlock::ImageUrl { .. });
    }
    let text = last_text
        .map(strip_channel_header)
        .filter(|t| !t.trim().is_empty())
        .map(str::to_string);
    let flat = text
        .as_deref()
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "));
    let preview = match flat {
        Some(f) if f.chars().count() > 80 => format!("{}…", f.chars().take(79).collect::<String>()),
        Some(f) => f,
        None if blocks.is_empty() => String::new(),
        None => "[non-text content]".to_string(),
    };
    (preview, text, blocks.len())
}

fn is_image_notice_text(text: &str) -> bool {
    if (text.starts_with("[image omitted: too large, ") || text.starts_with("[image unavailable: "))
        && text.ends_with(']')
    {
        return true;
    }
    if text.starts_with("[Failed to download image: ") && text.ends_with(']') {
        return true;
    }
    text.strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(" more image(s) omitted]"))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn strip_channel_header(text: &str) -> &str {
    let t = text.strip_prefix("[From User] ").unwrap_or(text);
    match t.find('\n') {
        Some(nl) => {
            let head = &t[..nl];
            if head.starts_with('[') && head.contains("[platform:") {
                &t[nl + 1..]
            } else {
                text
            }
        }
        None => {
            if t.starts_with('[') && t.contains("[platform:") {
                ""
            } else {
                text
            }
        }
    }
}

impl fmt::Debug for Mailbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mailbox")
            .field("steer_len", &self.steer.try_lock().map_or(0, |m| m.len()))
            .field("normal_len", &self.normal.try_lock().map_or(0, |m| m.len()))
            .finish_non_exhaustive()
    }
}

impl Mailbox {
    pub fn new() -> Self {
        Self {
            steer: Mutex::new(VecDeque::new()),
            normal: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
        }
    }

    pub async fn push(&self, input: AgentInput) {
        if matches!(input, AgentInput::Steer { .. }) {
            self.steer.lock().await.push_back(MailboxEntry::new(input));
        } else {
            self.normal.lock().await.push_back(MailboxEntry::new(input));
        }
        // 先广播醒所有工具等待者，再留一个 permit 给 idle 等待者
        self.notify.notify_waiters();
        self.notify.notify_one();
    }

    /// 当前轮可消费的用户 steer 是否已在 steer 队列（只 peek 不 pop，不截断：
    /// 截断会在前 20 条内部 steer 未被拉走时自锁；DuringTurn 拉取已优先挑用户 steer）。
    pub async fn has_user_steer(&self, current: Option<&InputOrigin>) -> bool {
        let q = self.steer.lock().await;
        q.iter().any(|entry| {
            matches!(
                &entry.input,
                AgentInput::Steer {
                    origin,
                    user_initiated: true,
                    ..
                } if steer_accepted_during_turn(origin.as_ref(), current)
            )
        })
    }

    /// 等待当前轮可消费的用户 steer 已在 mailbox（先注册通知再查队列）。
    pub async fn wait_for_user_steer(&self, current: Option<&InputOrigin>) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.has_user_steer(current).await {
                return;
            }
            notified.await;
        }
    }

    /// 放回队首：`take` 拿走的条目被拒时用它，排队顺序不变（编号会重发，
    /// 调用方需要按新的快照刷新界面）。
    pub async fn push_front(&self, input: AgentInput) {
        self.normal
            .lock()
            .await
            .push_front(MailboxEntry::new(input));
        self.notify.notify_one();
    }

    pub async fn push_steer(&self, content: Vec<ContentBlock>) {
        self.push(AgentInput::steer(content)).await;
    }

    /// 空闲起轮：批量消费与首条同来源的连续 steer，合并文本并带回该来源。
    /// 不同任务的评论各自留待后续轮次，避免合并后丢掉任务来源与轮次账。
    pub async fn try_pull_steer(&self, count: usize) -> (Vec<ContentBlock>, Option<InputOrigin>) {
        self.pull_steer(count, SteerMode::StartTurn).await
    }

    /// 轮次进行中：只消费无来源的 steer，以及与当前轮同来源（同任务或同任务
    /// 通知）的 steer；其他来源的 steer 跳过、留在队列里等空闲独立起轮（不堵队头）。
    pub async fn try_pull_turn_steer(
        &self,
        count: usize,
        current: Option<&InputOrigin>,
    ) -> (Vec<ContentBlock>, Option<InputOrigin>) {
        self.pull_steer(count, SteerMode::DuringTurn(current)).await
    }

    async fn pull_steer(
        &self,
        count: usize,
        mode: SteerMode<'_>,
    ) -> (Vec<ContentBlock>, Option<InputOrigin>) {
        let mut q = self.steer.lock().await;
        let mut picked: Vec<usize> = Vec::new();

        match mode {
            SteerMode::StartTurn => {
                let mut batch_origin: Option<Option<InputOrigin>> = None;
                for (idx, entry) in q.iter().enumerate() {
                    if picked.len() >= count {
                        break;
                    }
                    let AgentInput::Steer {
                        origin: entry_origin,
                        ..
                    } = &entry.input
                    else {
                        debug_assert!(false, "steer queue holds only Steer inputs");
                        break;
                    };
                    let accepted = match &batch_origin {
                        None => true,
                        Some(batch) => match (batch, entry_origin) {
                            (None, None) => true,
                            (Some(a), Some(b)) => a.same_source(b),
                            _ => false,
                        },
                    };
                    if !accepted {
                        // 空闲起轮保留前缀合并：跨任务 FIFO，交错批次留给后续轮。
                        break;
                    }
                    if batch_origin.is_none() {
                        batch_origin = Some(entry_origin.clone());
                    }
                    picked.push(idx);
                }
            }
            SteerMode::DuringTurn(current) => {
                // 跳过异来源继续后扫（不堵队头），用户触发 steer 优先占名额；
                // 选中后按下标升序合并，正文仍保持原 FIFO 顺序。
                for want_user in [true, false] {
                    for (idx, entry) in q.iter().enumerate() {
                        if picked.len() >= count {
                            break;
                        }
                        let AgentInput::Steer {
                            origin: entry_origin,
                            user_initiated: item_user,
                            ..
                        } = &entry.input
                        else {
                            debug_assert!(false, "steer queue holds only Steer inputs");
                            break;
                        };
                        if item_user != &want_user
                            || !steer_accepted_during_turn(entry_origin.as_ref(), current)
                        {
                            continue;
                        }
                        picked.push(idx);
                    }
                }
            }
        }

        picked.sort_unstable();
        let mut merged = Vec::new();
        let mut origin = None;
        for (pos, &idx) in picked.iter().enumerate() {
            let AgentInput::Steer {
                content: message,
                origin: entry_origin,
                ..
            } = &q[idx].input
            else {
                continue;
            };
            if pos == 0 {
                origin.clone_from(entry_origin);
            } else {
                merged.push(ContentBlock::Text {
                    text: "\n\n".to_string(),
                });
            }
            merged.extend(message.iter().cloned());
        }
        // 倒序按索引移除已取项：未取项保持原有相对顺序。
        for idx in picked.into_iter().rev() {
            q.remove(idx);
        }
        (merged, origin)
    }

    /// 批量消费 normal，最多 `count` 条 `AgentInput`
    pub async fn try_pull(&self, count: usize) -> Vec<AgentInput> {
        let mut q = self.normal.lock().await;
        let n = count.min(q.len());
        q.drain(..n).map(|entry| entry.input).collect()
    }

    /// 只读检查 steer 是否为空（Idle 分支插队判断）
    pub fn is_steer_empty(&self) -> bool {
        self.steer.try_lock().is_ok_and(|m| m.is_empty())
    }

    /// 检查双队列是否都为空
    pub fn is_empty(&self) -> bool {
        self.steer.try_lock().is_ok_and(|m| m.is_empty())
            && self.normal.try_lock().is_ok_and(|m| m.is_empty())
    }

    /// 双队列长度（steer, normal）——`MailboxChanged` 事件的载荷。
    pub async fn lens(&self) -> (usize, usize) {
        (
            self.steer.lock().await.len(),
            self.normal.lock().await.len(),
        )
    }

    /// 管理面快照：steer + normal 里的用户消息（控制输入不暴露）。
    pub async fn snapshot(&self) -> MailboxSnapshot {
        let item = |kind: MailboxItemKind, entry: &MailboxEntry| -> Option<MailboxItem> {
            let blocks: &[ContentBlock] = match &entry.input {
                AgentInput::Steer {
                    content: blocks, ..
                }
                | AgentInput::User {
                    content: blocks, ..
                } => blocks,
                _ => return None,
            };
            let (preview, text, blocks_len) = texts_of(blocks);
            Some(MailboxItem {
                id: entry.id.clone(),
                kind,
                preview,
                text,
                has_image: blocks
                    .iter()
                    .any(|b| !matches!(b, ContentBlock::Text { .. })),
                blocks_len,
                enqueued_at: entry.enqueued_at,
            })
        };
        let steer = self
            .steer
            .lock()
            .await
            .iter()
            .filter_map(|e| item(MailboxItemKind::Steer, e))
            .collect();
        let queue = self
            .normal
            .lock()
            .await
            .iter()
            .filter_map(|e| item(MailboxItemKind::Queue, e))
            .collect();
        MailboxSnapshot { steer, queue }
    }

    /// 撤回一条 pending（best-effort：已被消费则 false）。
    pub async fn remove(&self, id: &MailboxItemId) -> Option<AgentInput> {
        {
            let mut q = self.steer.lock().await;
            if let Some(index) = q.iter().position(|e| &e.id == id) {
                return Some(q.remove(index).expect("index from position").input);
            }
        }
        self.take(id).await
    }

    /// 从 normal 队列取出一条（移动语义；steer 队列不参与——steer 已
    /// 是最高优先，没有"再提升"的对象）。
    pub async fn take(&self, id: &MailboxItemId) -> Option<AgentInput> {
        let mut q = self.normal.lock().await;
        let index = q.iter().position(|e| &e.id == id)?;
        Some(q.remove(index).expect("index from position").input)
    }

    /// 是否还有该任务的未消费信封（供 `CancelTask` 定位目标会话）。
    pub async fn has_task(&self, task_id: TaskId) -> bool {
        for q in [&self.steer, &self.normal] {
            if q.lock()
                .await
                .iter()
                .any(|e| is_task_input(&e.input, task_id))
            {
                return true;
            }
        }
        false
    }

    /// 按任务撤回未消费的信封（`CancelTask`）：只动来源为 `task_id` 且入队时间不晚于
    /// `cutoff` 的 `User` / `Steer` 条目，同会话其他任务、普通消息与水位之后新投的
    /// 信封（如结案后重开）原样保留。
    pub async fn retract_task(
        &self,
        task_id: TaskId,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> usize {
        let mut removed = 0;
        for q in [&self.steer, &self.normal] {
            let mut q = q.lock().await;
            let before = q.len();
            q.retain(|e| !(is_task_input(&e.input, task_id) && e.enqueued_at <= cutoff));
            removed += before - q.len();
        }
        removed
    }

    /// 按范围清空（管理面操作；不同于 cancel 的全清，不影响 agent 运行）。
    /// normal 队列只清用户消息：控制输入（Compact/Rewind/…）是内部瞬态项
    /// （且 Rewind 带挂起的 `result_tx`），不动它们。
    pub async fn clear_scope(&self, scope: MailboxScope) -> Vec<AgentInput> {
        let mut dropped = Vec::new();
        if matches!(scope, MailboxScope::Steer | MailboxScope::All) {
            dropped.extend(self.steer.lock().await.drain(..).map(|e| e.input));
        }
        if matches!(scope, MailboxScope::Queue | MailboxScope::All) {
            let mut q = self.normal.lock().await;
            let (removed, kept) = q
                .drain(..)
                .partition::<VecDeque<_>, _>(|e| matches!(e.input, AgentInput::User { .. }));
            *q = kept;
            dropped.extend(removed.into_iter().map(|e| e.input));
        }
        dropped
    }

    /// 清空双队列（cancel 时使用）。
    pub async fn clear(&self) {
        self.steer.lock().await.clear();
        self.normal.lock().await.clear();
    }

    /// 等待有新消息到达（可配合 select! 使用）
    pub async fn wait_for_mail(&self) {
        // Fast path: if there's already mail, don't wait
        if !self.is_empty() {
            return;
        }
        self.notify.notified().await;
    }
}

impl Default for Mailbox {
    fn default() -> Self {
        Self::new()
    }
}
