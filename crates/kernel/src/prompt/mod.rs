use crate::memory;
use crate::skill::Skill;
use chrono::Local;
use std::fmt::Write;
use std::sync::Arc;

pub(crate) mod template;

/// Builder for system prompts with skill integration
///
/// Splits the spawn-time prompt into two parts for prompt-cache efficiency:
///
/// - [`build`](Self::build): the **static** system prompt — base template,
///   project memory/instruction, extension snippets, memory pointer, deferred
///   tool namespaces. Byte-identical across sessions on the same machine, so
///   provider prefix caches share it.
/// - [`build_env_message`](Self::build_env_message) and
///   [`build_skills_message`](Self::build_skills_message): the
///   **per-session** tail (`# Environment` block: date, workspace, OS, shell,
///   session id; then the skills index). The caller inserts them as two
///   fixed user messages right after the system message — env first,
///   skills second — so a skill change only invalidates the cache suffix
///   from the skills message onward.
#[derive(Debug, Default)]
pub struct SystemPromptBuilder<'a> {
    base_prompt: Option<&'a str>,
    skills: &'a [Arc<Skill>],
    working_dir: Option<&'a std::path::Path>,
    session_id: Option<&'a str>,
    project_instruction: Option<&'a str>,
    /// 扩展包 snippet 来源（`extensions/*/snippets/*.md`）；`None` = 不拼。
    data_dir: Option<&'a std::path::Path>,
    /// Static deferred-tool namespaces (config-derived, stable across connects)
    tool_namespaces: Vec<crate::tools::ToolNamespace>,
}

/// 项目指令（`projects.instruction`）注入上限，对齐 channel/session rules。
pub(crate) const PROJECT_INSTRUCTION_MAX_BYTES: usize = 4096;

/// AGENTS.md / CLAUDE.md 单文件注入上限。项目约定文件由人维护、随项目
/// 增长不受控；封顶防单个巨型文件拖肥每个 prompt（截断带标记）。
/// 上限取 16 KiB 的理由：yomi 自己的 AGENTS.md 约 10.7 KiB，上限必须
/// 罩住「agent 正在维护该项目」的自举场景；更大的文件（如外部仓库
/// 35K 的历史累积）被截断是可接受代价。
pub(crate) const PROJECT_MEMORY_MAX_BYTES: usize = 16 * 1024;
const TOOL_NAMESPACES_MAX_BYTES: usize = 4096;
const TOOL_NAMESPACE_DESC_MAX_BYTES: usize = 250;

/// 剥离 GUI 项目面板用于回显的末尾元数据注释块，不注入模型上下文。
fn strip_project_paths_meta(s: &str) -> &str {
    const NL: &str = "\n<!-- yomi:project-paths\n";
    const CRLF: &str = "\r\n<!-- yomi:project-paths\r\n";
    let start = [s.rfind(NL), s.rfind(CRLF)]
        .into_iter()
        .flatten()
        .max()
        .map(|idx| idx + 1)
        .or_else(|| {
            (s.starts_with("<!-- yomi:project-paths\n")
                || s.starts_with("<!-- yomi:project-paths\r\n"))
            .then_some(0)
        });
    match start {
        Some(idx) if s.ends_with("\n-->") => s[..idx].trim_end(),
        _ => s,
    }
}

const SKILL_SECTION_HEADER: &str = "# Skills\nIMPORTANT: before replying, you must scan available skills and load skill content with `read` tool when a request matches its description.\n\n";

/// 空态提示：无条目时 path 线索随之缺席，agent 无从推断新 skill 的安装
/// 落点。只给全局层一个推荐路径，不罗列三层目录（2026-09-25 hrli：精简优先）。
const SKILL_EMPTY_HINT: &str =
    "# Skills\nNone installed. To add one, create `<name>/SKILL.md` under `~/.agents/skills/` (see `yomi doc skills`).\n\n";

/// First line of the session-environment user message (date, CWD, OS,
/// shell, session id). Marks the message so spawn can recognize and refresh
/// it on session resume instead of stacking a duplicate.
pub const SESSION_ENV_MARKER: &str = "<!-- yomi:session-env -->";

/// First line of the session-skills user message (project rules, project
/// instruction, memory pointer, skills index). Sits after the env message: a
/// skill install/remove or an AGENTS.md edit only invalidates the cache from
/// here onward, the SP + env stay cached.
pub const SESSION_SKILLS_MARKER: &str = "<!-- yomi:session-skills -->";

fn is_marked_user_message(m: &crate::types::Message, marker: &str) -> bool {
    m.role == crate::types::Role::User
        && m.content
            .first()
            .and_then(|c| c.as_text())
            .is_some_and(|t| t.starts_with(marker))
}

/// Whether `m` is the session-environment message produced by
/// [`SystemPromptBuilder::build_env_message`].
pub fn is_session_env_message(m: &crate::types::Message) -> bool {
    is_marked_user_message(m, SESSION_ENV_MARKER)
}

/// Whether `m` is the session-skills message produced by
/// [`SystemPromptBuilder::build_skills_message`].
pub fn is_session_skills_message(m: &crate::types::Message) -> bool {
    is_marked_user_message(m, SESSION_SKILLS_MARKER)
}

/// Insert or refresh the two fixed session messages at the head of a
/// history whose system messages are already filtered out: env first,
/// skills second. Any pre-existing copies (resume, tampered storage,
/// compacted tails) are removed first, so the pair always appears exactly
/// once, at the head.
pub fn upsert_session_messages(
    history: &mut Vec<Arc<crate::types::Message>>,
    env_message: crate::types::Message,
    skills_message: crate::types::Message,
) {
    history.retain(|m| !is_session_env_message(m) && !is_session_skills_message(m));
    history.insert(0, Arc::new(skills_message));
    history.insert(0, Arc::new(env_message));
}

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
    pub agent_name: &'a str,
    pub is_sub_agent: bool,
    pub enable_attachments: bool,
    pub channel_routed: bool,
    /// Whether the session's own chat is watch-on (always `false` for
    /// sub-agents, which never speak as the chat's watch voice).
    pub is_watch_mode: bool,
    /// Channel instance name for the SP template (when channel-routed).
    pub channel: Option<&'a str>,
    /// Platform name (`feishu` / `telegram` / `weixin`) for the SP template.
    pub platform: Option<&'a str>,
    /// Chat id for the SP template (inherited from the parent for
    /// sub-agents; independent of `rules_chat`).
    pub chat_id: Option<&'a str>,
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

/// Assemble the system prompt for one spawn: render the sub-agent template
/// body (when present) or the base prompt as a Jinja template with the
/// session's context vars (capability/watch contracts live in `sp.md`).
/// Rules layers then append verbatim when present: channel rules
/// (chat-scoped, [`channel_rules_section`]) then session rules (this session
/// only, [`session_rules_section`]) — the narrower scope speaks last and
/// wins conflicts for this session only.
pub(crate) async fn compose_system_prompt(parts: SystemPromptParts<'_>) -> String {
    let mut tpl_ctx = template::SpTemplateContext::new(parts.agent_name);
    tpl_ctx.is_watch_mode = parts.is_watch_mode;
    tpl_ctx.is_sub_agent = parts.is_sub_agent;
    tpl_ctx.channel_routed = parts.channel_routed;
    tpl_ctx.enable_attachments = parts.enable_attachments;
    tpl_ctx.channel = parts.channel.unwrap_or("");
    tpl_ctx.platform = parts.platform.unwrap_or("");
    tpl_ctx.chat_id = parts.chat_id.unwrap_or("");

    let source = parts.template_body.as_deref().unwrap_or(&parts.base_prompt);
    let mut prompt = template::render(source, tpl_ctx, parts.data_dir);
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

    /// 注入项目级自定义指令（拼在 `AGENTS.md` 之后、扩展 snippets 之前）。
    #[must_use]
    pub const fn with_project_instruction(mut self, instruction: Option<&'a str>) -> Self {
        self.project_instruction = instruction;
        self
    }

    /// 拼接已安装扩展包的 snippets（`extensions/*/snippets/*.md`）。
    #[must_use]
    pub const fn with_data_dir(mut self, dir: &'a std::path::Path) -> Self {
        self.data_dir = Some(dir);
        self
    }

    /// 注入静态 deferred 工具命名空间索引（来自配置，不随连接状态变）。
    #[must_use]
    pub fn with_tool_namespaces(mut self, namespaces: Vec<crate::tools::ToolNamespace>) -> Self {
        self.tool_namespaces = namespaces;
        self
    }

    /// Build the **static** system prompt: base template, extension
    /// snippets, deferred tool namespaces. Everything per-session or
    /// per-project (skills index, `# Environment`, AGENTS.md, project
    /// instruction, memory pointer) lives in the two fixed user messages —
    /// see `build_env_message`/`build_skills_message`. Byte-identical across
    /// sessions on the same machine so provider prefix caches share the bulk.
    pub async fn build(&self) -> String {
        let base = self
            .base_prompt
            .unwrap_or("You are a helpful AI coding assistant.")
            .trim();

        let mut prompt = base.to_string();

        // Extension package snippets: installed conventions (e.g. the
        // memory system's rules) injected verbatim, extension name as the
        // section title. Zero cost when no extension ships snippets
        // (existence gated). Per-project content (AGENTS.md, project
        // instruction, memory pointer) deliberately NOT here — it would
        // vary the SP per project and break cross-project prefix sharing;
        // it lives in the session-skills user message instead.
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

        if !self.tool_namespaces.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&render_tool_namespaces_section(&self.tool_namespaces));
        }

        prompt
    }

    /// Build the **per-session environment** user message: [`SESSION_ENV_MARKER`]
    /// first line, then the `# Environment` block (date, workspace, OS, shell,
    /// session id). Fixed position right after the system message keeps the
    /// provider prefix cache valid; a new day only invalidates the cache
    /// from this small message onward, not the whole system prompt.
    pub fn build_env_message(&self) -> String {
        let mut prompt = String::from(SESSION_ENV_MARKER);
        prompt.push_str("\n# Environment\n");
        // 手册入口一行带过：说明书正文不进 prompt（成本按 turn 计），
        // `yomi doc`（编进二进制、版本锁死）是权威文档源。
        let _ = write!(
            prompt,
            "agent kernel: Yomi (manual: `yomi doc [topic]` — about skills, config, mcp, channels, sessions, cron, tasks, daemon, extensions, debug)\nDate: {}",
            Local::now().format("%Y-%m-%d")
        );
        if let Some(cwd) = self.working_dir {
            let _ = write!(prompt, "\nWorkspace: {}", cwd.display());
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

    /// Build the **session-skills** user message: [`SESSION_SKILLS_MARKER`]
    /// first line, then the per-project sections (project rules from
    /// AGENTS.md/CLAUDE.md, project instruction, memory pointer) and the
    /// skills index. Sits after the env message so a skill install or an
    /// AGENTS.md edit invalidates only the cache suffix from here on — the
    /// SP stays byte-identical across projects on one machine.
    pub async fn build_skills_message(&self) -> String {
        let mut prompt = String::from(SESSION_SKILLS_MARKER);

        // Project rules：AGENTS.md（无则 CLAUDE.md）原文，单文件封顶
        // PROJECT_MEMORY_MAX_BYTES（人维护的约定文件随项目增长不受控，
        // 截断带标记）。
        if let Some(cwd) = self.working_dir {
            if let Ok(memory) = memory::load(cwd).await {
                for file in memory.files() {
                    let content = crate::utils::strs::truncate_with_suffix(
                        file.content.trim(),
                        PROJECT_MEMORY_MAX_BYTES,
                        "\n\n(truncated)",
                    );
                    if content.is_empty() {
                        continue;
                    }
                    let name = file
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let _ = write!(prompt, "\n\n# Project Rules ({name})\n{content}");
                }
            }
        }

        // 项目指令（projects.instruction）：同层约定 AGENTS.md 优先，故
        // 排在 Project Rules 之后。剥掉机器相关的 paths 元数据块再注入。
        if let Some(raw) = self.project_instruction {
            let trimmed = strip_project_paths_meta(raw.trim_end()).trim();
            if !trimmed.is_empty() {
                prompt.push_str("\n\n# Project Instruction\n");
                prompt.push_str(&crate::utils::strs::truncate_with_suffix(
                    trimmed,
                    PROJECT_INSTRUCTION_MAX_BYTES,
                    "\n\n(truncated)",
                ));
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

        if self.skills.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(SKILL_EMPTY_HINT);
        } else {
            prompt.push_str("\n\n");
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
        prompt
    }
}

fn render_tool_namespaces_section(namespaces: &[crate::tools::ToolNamespace]) -> String {
    let mut sorted: Vec<&crate::tools::ToolNamespace> = namespaces.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    sorted.dedup_by(|a, b| a.name == b.name);

    let mut body = String::from(
        "# Deferred tool namespaces\n\
         Not declared upfront — load with `tool_search` (applies next model call).\n",
    );
    for ns in sorted {
        let summary = ns
            .description
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let summary = crate::utils::strs::truncate_with_suffix(
            &summary,
            TOOL_NAMESPACE_DESC_MAX_BYTES,
            "...",
        );
        let line = if summary.is_empty() {
            format!("- {}\n", ns.name)
        } else {
            format!("- {}: {}\n", ns.name, summary)
        };
        if body.len() + line.len() > TOOL_NAMESPACES_MAX_BYTES {
            if body.len() + 6 <= TOOL_NAMESPACES_MAX_BYTES {
                body.push_str("- ...\n");
            }
            break;
        }
        body.push_str(&line);
    }
    body.trim_end().to_string()
}

#[cfg(test)]
#[path = "prompt_test.rs"]
mod tests;
