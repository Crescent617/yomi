use crate::memory;
use crate::skill::Skill;
use chrono::Local;
use std::fmt::Write;
use std::sync::Arc;

/// Builder for system prompts with skill integration
#[derive(Debug, Default)]
pub struct SystemPromptBuilder<'a> {
    base_prompt: Option<&'a str>,
    skills: &'a [Arc<Skill>],
    working_dir: Option<&'a std::path::Path>,
    session_id: Option<&'a str>,
    /// 扩展包 snippet 来源（`extensions/*/snippets/*.md`）；`None` = 不拼。
    data_dir: Option<&'a std::path::Path>,
}

const SKILL_SECTION_HEADER: &str = "# Skills\nIMPORTANT: before replying, you must scan available skills and load skill content with `read` tool when a request matches its description.\n\n";

/// 空态提示：无条目时 path 线索随之缺席，agent 无从推断新 skill 的安装
/// 落点。只给全局层一个推荐路径，不罗列三层目录（2026-09-25 hrli：精简优先）。
const SKILL_EMPTY_HINT: &str =
    "# Skills\nNone installed. To add one, create `<name>/SKILL.md` under `~/.agents/skills/` (see `yomi doc skills`).\n\n";

/// Attachment contract for every non-sub-agent session (when the
/// `attachments` feature is on): files declared in a `<yomi_attachments>`
/// block reach the user as attachments alongside the message — on
/// card-capable channels images render inline at the block's position
/// in the text, other files go as follow-up file messages; the app
/// shows clickable items. Appended to the base prompt by the conductor
/// at spawn time. Sub-agents never get it: a sub-agent's parent decides
/// what becomes an attachment.
pub(crate) const ATTACHMENTS_SECTION: &str = "# Attachments\nTo attach files to your reply, include an attachments block, one path per line (absolute, `~/`-prefixed, or relative to the workspace). On card-capable surfaces, only images render inline, at the block's position; other files go as follow-up file messages:\n\n<yomi_attachments>\noutput/plot.png\n</yomi_attachments>\n\nTo show this syntax to the user instead of attaching files, wrap it in a fenced code block.";

/// Mention contract for channel-routed sessions: `<@USER_ID>` in a reply
/// is rewritten by each platform adapter into its native mention (feishu
/// `<at id=…>`, telegram `tg://user?id=…`). Sub-agents and local sessions
/// never get it — no platform is there to render it.
pub(crate) const MENTIONS_SECTION: &str = "# Mentions\nTo mention a user in your reply, write `<@USER_ID>` — the platform renders it as a real mention with notification. Use it only when warranted: the user asked you to @ someone, or you are addressing a bot — in that case the mention is required (it won't receive your message otherwise). Never @ any human gratuitously.";

/// Legacy control token from the removed end-of-turn marker feature. It is
/// no longer taught in prompts nor honored by the agent loop; display layers
/// still strip a trailing token so sessions recorded while the feature
/// existed do not render control text.
pub const END_TURN_MARKER: &str = "__YOMI_END_TURN__";

/// 展示层剥离末尾的旧回合终止标记：标记已退役，存储不动，只剥末尾——
/// trim 尾部空白后不以标记结尾的文本原样返回（正文中间的惰性文本保持可见）。
#[must_use]
pub fn strip_end_turn_marker(text: &str) -> &str {
    let trimmed = text.trim_end();
    match trimmed.strip_suffix(END_TURN_MARKER) {
        Some(head) => head.trim_end(),
        None => text,
    }
}

/// Watch-observer contract for a watched chat's session (`/watch`,
/// mapping kind `watch`). Deliberately minimal: state the mode (every
/// message is mirrored for observation), the hard boundary (nothing the
/// session outputs reaches the chat), and the only way out (speak via
/// skill — stated as exclusivity: only skill-sent messages are visible,
/// 2026-09-21 hrli 要求强调). No operational hints — the skill list is in the prompt
/// already, and the message headers carry the reply anchors; when to
/// speak is the agent's own judgement. The single format note
/// (undownloaded `[lark_image: KEY]` / lark-file placeholders, fetchable
/// via the header's `msg_id`) is message comprehension, not an operation
/// nudge. Appended to the base prompt by
/// the conductor at spawn (while the routing row's kind is `watch`), so
/// it survives context compaction.
pub(crate) fn watch_section(channel_name: &str, chat_id: &str) -> String {
    format!(
        "# Watch mode\n\
         You are in watch mode for chat `{chat_id}` on channel `{channel_name}`: every \
         non-command message here is mirrored to you for observation.\n\
         Nothing you output reaches the chat: your reply text is never posted, and no cards or \
         reactions mark your runs.\n\
         If you think a reply is needed, speak via skill — only messages sent through a \
         skill are visible to the chat.\n\
         Images and files are mirrored undownloaded: `[<platform>_image: KEY]` / \
         `[file: name (lark_file_key: KEY)]` — fetch via skill using the header's msg_id."
    )
}

/// Contract sections appended after the base prompt for non-sub-agent
/// sessions (the caller owns that gate): attachment syntax when the
/// feature is on, mention syntax when a platform is there to render it
/// (channel-routed sessions). Each enabled section leads with a blank
/// line, so the result appends to the base prompt verbatim.
pub(crate) fn contract_sections(enable_attachments: bool, channel_routed: bool) -> String {
    let mut sections = String::new();
    if enable_attachments {
        sections = format!("{sections}\n\n{ATTACHMENTS_SECTION}");
    }
    if channel_routed {
        sections = format!("{sections}\n\n{MENTIONS_SECTION}");
    }
    sections
}

/// Channel rules: `<data_dir>/channels/rules/<chat_id>.md`, appended to
/// the prompt **verbatim** at spawn when the file exists and is
/// non-empty — no header, no framing, the file speaks for itself (the
/// capability contract lives in workspace skills, not in the prompt). No
/// file → no injection: zero prompt noise for chats
/// without rules. Capped at [`SESSION_RULES_MAX_BYTES`] with a
/// truncation marker so an oversized file can't bloat every prompt.
pub(crate) const SESSION_RULES_MAX_BYTES: usize = 4096;

/// `None` when the id can't safely name a rules file: chat ids arrive
/// in platform payloads, so an unvalidated id like `../../etc/x` would
/// make the daemon read an arbitrary `.md` file into the system prompt
/// (exfiltrated via the agent's reply).
/// Only `[A-Za-z0-9_-]` ids may name a rules file.
fn valid_rules_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The chat-scoped rules file shared by every session of one chat
/// (chat-level, thread, doc-comment, watch observer alike):
/// `<data_dir>/channels/rules/<chat_id>.md`. Only `[A-Za-z0-9_-]` ids
/// may name a rules file — an id like `../../etc/x` would make the
/// daemon read an arbitrary `.md` into the system prompt.
pub(crate) fn channel_rules_path(
    data_dir: &std::path::Path,
    chat_id: &str,
) -> Option<std::path::PathBuf> {
    valid_rules_id(chat_id).then(|| {
        data_dir
            .join("channels")
            .join("rules")
            .join(format!("{chat_id}.md"))
    })
}

/// The session-scoped rules file applying to ONE session only:
/// `<data_dir>/sessions/rules/<session_id>.md`. Same id-charset guard
/// as [`channel_rules_path`]; session ids are ULIDs, so this never
/// rejects a real one.
pub(crate) fn session_rules_path(
    data_dir: &std::path::Path,
    session_id: &str,
) -> Option<std::path::PathBuf> {
    valid_rules_id(session_id).then(|| {
        data_dir
            .join("sessions")
            .join("rules")
            .join(format!("{session_id}.md"))
    })
}

/// Bounded read of one rules file: missing/empty/unreadable → `None`;
/// oversized → capped at [`SESSION_RULES_MAX_BYTES`] with a marker
/// (UTF-8 boundary safe). Each file is capped independently.
async fn read_rules_file(path: &std::path::Path) -> Option<String> {
    use tokio::io::AsyncReadExt;

    let file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            // 权限等错误降级为"无规则"，但留下可诊断的日志。
            tracing::warn!(path = %path.display(), "cannot open channel rules: {e}");
            return None;
        }
    };
    let mut buf = Vec::new();
    if let Err(e) = file
        .take(SESSION_RULES_MAX_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .await
    {
        tracing::warn!(path = %path.display(), "cannot read channel rules: {e}");
        return None;
    }

    let truncated = buf.len() > SESSION_RULES_MAX_BYTES;
    // UTF-8 安全截断：逐字节回退到 char 边界（截断点可能落在多字节字符
    // 中间；未截断时 end == buf.len() 即全文末尾，天然是边界）。
    let mut end = buf.len().min(SESSION_RULES_MAX_BYTES);
    while end > 0 && end < buf.len() && (buf[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    // 非 UTF-8 文件按"无规则"处理（与 read_to_string 失败的旧语义一致）。
    let content = std::str::from_utf8(&buf[..end]).ok()?.trim();
    if content.is_empty() {
        return None;
    }
    if truncated {
        return Some(format!("{content}\n\n(truncated)"));
    }
    Some(content.to_string())
}

/// Read the chat's rules for prompt injection: verbatim, capped, no
/// framing — the file speaks for itself. Missing/empty → `None` (zero
/// prompt noise).
pub(crate) async fn channel_rules_section(
    data_dir: &std::path::Path,
    chat_id: &str,
) -> Option<String> {
    read_rules_file(&channel_rules_path(data_dir, chat_id)?).await
}

/// Read the session's own rules for prompt injection — same verbatim/
/// capped/no-framing semantics as [`channel_rules_section`]; the two
/// layers differ only in scope.
pub(crate) async fn session_rules_section(
    data_dir: &std::path::Path,
    session_id: &str,
) -> Option<String> {
    read_rules_file(&session_rules_path(data_dir, session_id)?).await
}

/// Everything needed to assemble a session's spawn-time system prompt.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct SystemPromptParts<'a> {
    pub base_prompt: String,
    pub template_body: Option<String>,
    pub is_sub_agent: bool,
    pub enable_attachments: bool,
    pub channel_routed: bool,
    /// `(channel_name, chat_id)` — set while the session's chat is
    /// watch-on (derived from its routing row; see [`watch_section`]).
    pub watch: Option<(&'a str, &'a str)>,
    /// Chat id selecting the channel rules file when the session is
    /// channel-routed (see [`channel_rules_section`]); `None` for
    /// local/sub-agent sessions (no chat to hang rules on).
    pub rules_chat: Option<&'a str>,
    /// Session id selecting the session-scoped rules file (see
    /// [`session_rules_section`]) — the only rules layer local/GUI
    /// sessions have. `None` for sub-agents (a sub-agent is a tool,
    /// not a chat voice).
    pub rules_session: Option<&'a str>,
    pub data_dir: &'a std::path::Path,
}

/// Assemble the system prompt for one spawn. Template body wins outright;
/// otherwise a main session gets base + capability contract sections
/// (attachments, mentions) + the watch-observer section when it observes
/// a chat, while sub-agents keep the bare base. Either way the rules
/// layers append verbatim when present: channel rules (chat-scoped,
/// [`channel_rules_section`]) then session rules (this session only,
/// [`session_rules_section`]) — the narrower scope speaks last and wins
/// conflicts for this session only.
pub(crate) async fn compose_system_prompt(parts: SystemPromptParts<'_>) -> String {
    let mut prompt = match &parts.template_body {
        Some(t) => t.clone(),
        None if !parts.is_sub_agent => {
            let mut p = parts.base_prompt;
            p.push_str(&contract_sections(
                parts.enable_attachments,
                parts.channel_routed,
            ));
            if let Some((channel, chat_id)) = parts.watch {
                p = format!("{p}\n\n{}", watch_section(channel, chat_id));
            }
            p
        }
        None => parts.base_prompt,
    };
    if let Some(chat_id) = parts.rules_chat {
        if let Some(rules) = channel_rules_section(parts.data_dir, chat_id).await {
            prompt = format!("{prompt}\n\n{rules}");
        }
    }
    // Session rules speak after channel rules: the narrower scope wins
    // conflicts for this session only.
    if let Some(session_id) = parts.rules_session {
        if let Some(rules) = session_rules_section(parts.data_dir, session_id).await {
            prompt = format!("{prompt}\n\n{rules}");
        }
    }
    prompt
}

/// Memory library pointer, injected only when a memory index actually exists
/// (project `.agents/memory/MEMORY.md` and/or global `~/.agents/memory/MEMORY.md`).
/// The convention lives in the system prompt; the facts live in the files —
/// same pattern as the skills section.
const MEMORY_SECTION_HEADER: &str = "# Memory\nYou have a persistent memory library. Skim its index before starting work, and record new durable facts (build gotchas, root causes, user preferences) back into it: one fact per line in MEMORY.md, details in topic files beside it.\n\n";

impl<'a> SystemPromptBuilder<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn base_prompt(mut self, prompt: &'a str) -> Self {
        self.base_prompt = Some(prompt);
        self
    }

    #[must_use]
    pub const fn with_skills(mut self, skills: &'a [Arc<Skill>]) -> Self {
        self.skills = skills;
        self
    }

    #[must_use]
    pub const fn with_working_dir(mut self, dir: &'a std::path::Path) -> Self {
        self.working_dir = Some(dir);
        self
    }

    #[must_use]
    pub fn with_session_id(mut self, session_id: &'a str) -> Self {
        self.session_id = Some(session_id);
        self
    }

    /// 拼接已安装扩展包的 snippets（`extensions/*/snippets/*.md`）。
    #[must_use]
    pub const fn with_data_dir(mut self, dir: &'a std::path::Path) -> Self {
        self.data_dir = Some(dir);
        self
    }

    /// Build system prompt, loading project memory from `working_dir` if set
    pub async fn build(self) -> String {
        let base = self
            .base_prompt
            .unwrap_or("You are a helpful AI coding assistant.")
            .trim();

        let mut prompt = base.to_string();

        // Load and append project memory from working_dir if available
        if let Some(cwd) = self.working_dir {
            if let Ok(memory) = memory::load(cwd).await {
                for file in memory.files() {
                    prompt.push_str("\n\n");
                    prompt.push_str(file.content.trim());
                }
            }
        }

        // Extension package snippets: installed conventions (e.g. the
        // memory system's rules) injected verbatim, extension name as the
        // section title. Positioned after project memory — conventions
        // precede the capability list (skills index comes later, after
        // the # Memory pointer section).
        // Zero cost when no extension ships snippets (existence gated).
        if let Some(dir) = self.data_dir {
            // TTL 缓存 + 并发单飞（对齐 skills 的 SkillLoader）；TTL 即
            // snippet 改动的生效延迟上限。
            let snippets = crate::extension::SnippetLoader::global().load(dir).await;
            for snippet in snippets.iter() {
                prompt.push_str("\n\n# Extension: ");
                prompt.push_str(&snippet.ext);
                prompt.push('\n');
                prompt.push_str(snippet.content.trim());
            }
        }

        // Memory library pointer (existence-gated): absent directories
        // inject nothing, so non-memory projects pay zero prompt cost.
        let mut memory_lines: Vec<String> = Vec::new();
        if let Some(cwd) = self.working_dir {
            let project_index = cwd.join(".agents").join("memory").join("MEMORY.md");
            if tokio::fs::try_exists(&project_index).await.unwrap_or(false) {
                memory_lines.push(format!("- Project: {}", project_index.display()));
            }
        }
        let global_index = crate::utils::path::expand_tilde("~/.agents/memory/MEMORY.md");
        if tokio::fs::try_exists(&global_index).await.unwrap_or(false) {
            memory_lines.push(format!("- Global: {}", global_index.display()));
        }
        if !memory_lines.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(MEMORY_SECTION_HEADER);
            for line in memory_lines {
                prompt.push_str(&line);
                prompt.push('\n');
            }
        }

        prompt.push_str("\n\n");

        if self.skills.is_empty() {
            prompt.push_str(SKILL_EMPTY_HINT);
        } else {
            prompt.push_str(SKILL_SECTION_HEADER);
            prompt.push_str("## Available Skills\n");
            for skill in self.skills {
                let _ = write!(
                    prompt,
                    "name: {}\ndescription: {}\npath: {}\n\n",
                    skill.name,
                    skill.description,
                    skill.source_path.display()
                );
            }
        }

        prompt.push_str("# Environment\n");
        // 手册入口一行带过：说明书正文不进 prompt（成本按 turn 计），
        // `yomi doc`（编进二进制、版本锁死）是权威文档源。
        let _ = write!(
            prompt,
            "agent kernel: Yomi (manual: `yomi doc [topic]` — about skills, config, channels, sessions, cron, tasks, daemon, extensions, debug)\nDate: {}",
            Local::now().format("%Y-%m-%d")
        );
        if let Some(cwd) = self.working_dir {
            let _ = write!(prompt, "\nCWD: {}", cwd.display());
        }
        let _ = write!(
            prompt,
            "\nOS: {} ({})",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        // shell 工具的执行解释器：工具 desc 保持平台无关（见
        // tools/shell.rs 的 DESC 注释），种类与路径在此处按会话告知。
        let shell = crate::utils::shell::detect();
        let shell_kind = match shell.kind {
            crate::utils::shell::ShellKind::Posix => "posix",
            crate::utils::shell::ShellKind::PowerShell => "powershell",
            crate::utils::shell::ShellKind::Cmd => "cmd",
        };
        let _ = write!(prompt, "\nShell: {} ({shell_kind})", shell.path.display());
        if let Some(session_id) = self.session_id {
            let _ = write!(prompt, "\nSession: {session_id}");
        }
        prompt
    }
}

#[cfg(test)]
#[path = "prompt_test.rs"]
mod tests;
