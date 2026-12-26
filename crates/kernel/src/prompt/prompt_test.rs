use super::*;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("yomi-prompt-test-{tag}-{}", std::process::id()))
}

#[tokio::test]
async fn memory_pointer_injected_when_project_index_exists() {
    let dir = temp_dir("exists");
    let mem_dir = dir.join(".agents").join("memory");
    std::fs::create_dir_all(&mem_dir).unwrap();
    std::fs::write(mem_dir.join("MEMORY.md"), "- fact\n").unwrap();

    let skills = SystemPromptBuilder::new()
        .base_prompt("base")
        .with_working_dir(&dir)
        .build_skills_message()
        .await;

    assert!(skills.contains("# Memory"));
    assert!(skills.contains(&format!(
        "- Project: {}",
        mem_dir.join("MEMORY.md").display()
    )));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn memory_pointer_absent_without_project_index() {
    let dir = temp_dir("absent");
    std::fs::create_dir_all(&dir).unwrap();

    let skills = SystemPromptBuilder::new()
        .base_prompt("base")
        .with_working_dir(&dir)
        .build_skills_message()
        .await;

    // 项目索引不存在时不出现 Project 行；全局索引存在与否取决于环境，不断言。
    assert!(!skills.contains("- Project:"));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn environment_section_names_detected_shell() {
    // shell 工具 desc 平台无关，解释器种类/路径由 Environment 段告知。
    // kind 映射在此独立复制一份——impl 的三臂若写错（方言标错，Windows
    // 上模型会按错误方言写命令），本断言才会红。
    let prompt = SystemPromptBuilder::new()
        .base_prompt("base")
        .build_env_message();
    let shell = crate::utils::shell::detect();
    let kind = match shell.kind {
        crate::utils::shell::ShellKind::Posix => "posix",
        crate::utils::shell::ShellKind::PowerShell => "powershell",
        crate::utils::shell::ShellKind::Cmd => "cmd",
    };
    let needle = format!("Shell: {} ({kind})", shell.path.display());
    assert!(prompt.contains(&needle), "missing `{needle}` in:\n{prompt}");
}

#[tokio::test]
async fn environment_section_points_to_builtin_manual() {
    // 一行指针覆盖"手册在哪"的盲区；说明书正文不进 SP，权威源是 `yomi doc`。
    let prompt = SystemPromptBuilder::new()
        .base_prompt("base")
        .build_env_message();
    assert!(prompt.contains("manual: `yomi doc [topic]`"));
    assert!(prompt.contains(
        "skills, config, mcp, channels, sessions, cron, tasks, daemon, extensions, debug"
    ));
}

#[tokio::test]
async fn builtin_sp_matches_legacy_rust_assembly() {
    // 契约段从 Rust 常量迁入 `sp.md` 后，默认配置下各模式的输出必须与
    // 旧版逐字一致（含空行）。
    const ATTACHMENTS: &str = "# Attachments\nTo attach files to your reply, include an attachments block, one path per line (absolute, `~/`-prefixed, or relative to the workspace). On card-capable surfaces, only images render inline, at the block's position; other files go as follow-up file messages:\n\n<yomi_attachments>\noutput/plot.png\n</yomi_attachments>\n\nTo show this syntax to the user instead of attaching files, wrap it in a fenced code block.";
    const MENTIONS: &str = "# Mentions\nTo mention a user in your reply, write `<@USER_ID>` — the platform renders it as a real mention with notification. Use it only when warranted: the user asked you to @ someone, or you are addressing a bot — in that case the mention is required (it won't receive your message otherwise). Never @ any human gratuitously.";
    let watch = "# Watch mode\nYou are in watch mode for chat `oc_1` on channel `feishu`: every non-command message here is mirrored to you for observation.\nNothing you output reaches the chat: your reply text is never posted, and no cards or reactions mark your runs.\nIf you think a reply is needed, speak via skill — only messages sent through a skill are visible to the chat.\nImages and files are mirrored undownloaded: `[<platform>_image: KEY]` / `[file: name (lark_file_key: KEY)]` — fetch via skill using the header's msg_id.";

    let base = crate::agent::DEFAULT_SYSTEM_PROMPT
        .replace("{{name}}", "Yomi")
        .split("\n{%- if not is_sub_agent %}")
        .next()
        .unwrap()
        .trim_end()
        .to_string();

    let tmp = tempfile::TempDir::new().unwrap();
    for (is_sub, attachments, routed, is_watch) in [
        (false, true, false, false),
        (false, false, true, false),
        (false, true, true, true),
        (true, true, true, false),
    ] {
        let mut expected = base.clone();
        if !is_sub {
            if attachments {
                expected.push_str(&format!("\n\n{ATTACHMENTS}"));
            }
            if routed {
                expected.push_str(&format!("\n\n{MENTIONS}"));
            }
            if is_watch {
                expected.push_str(&format!("\n\n{watch}"));
            }
        }
        let actual = compose_system_prompt(SystemPromptParts {
            base_prompt: crate::agent::DEFAULT_SYSTEM_PROMPT.into(),
            template_body: None,
            agent_name: "Yomi",
            is_sub_agent: is_sub,
            enable_attachments: attachments,
            channel_routed: routed,
            is_watch_mode: is_watch,
            channel: routed.then_some("feishu"),
            platform: routed.then_some("feishu"),
            chat_id: routed.then_some("oc_1"),
            rules_chat: routed.then_some("oc_1"),
            rules_session: None,
            data_dir: tmp.path(),
        })
        .await;
        assert_eq!(
            actual, expected,
            "mismatch for sub={is_sub} watch={is_watch}"
        );
        assert!(!actual.contains("{%"), "unrendered tag: {actual}");
    }
}

#[tokio::test]
async fn skill_section_indexes_only_top_level_skills() {
    // loader → prompt 链路：套件子 skill 不进索引，由父级 SKILL.md 路由。
    let dir = temp_dir("skills-top-level");
    let skills_dir = dir.join("skills");
    let suite = skills_dir.join("suite");
    std::fs::create_dir_all(suite.join("child")).unwrap();
    std::fs::write(
        suite.join("SKILL.md"),
        "---\ndescription: parent router\n---\n",
    )
    .unwrap();
    std::fs::write(
        suite.join("child/SKILL.md"),
        "---\ndescription: nested child\n---\n",
    )
    .unwrap();

    let skills = crate::skill::SkillScanner::new(vec![skills_dir])
        .load_all()
        .await;
    let prompt = SystemPromptBuilder::new()
        .base_prompt("base")
        .with_skills(&skills)
        .build_skills_message()
        .await;

    assert!(prompt.contains("name: suite\n"));
    assert!(prompt.contains("parent router"));
    assert!(!prompt.contains("suite:child"));
    assert!(!prompt.contains("nested child"));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn empty_skill_section_hints_install_location() {
    // 无 skill 时条目级 path 线索缺席，必须显式给出安装落点。
    let prompt = SystemPromptBuilder::new()
        .base_prompt("base")
        .build_skills_message()
        .await;

    assert!(prompt.contains("# Skills"));
    assert!(prompt.contains("~/.agents/skills"));
    assert!(prompt.contains("yomi doc skills"));
    assert!(!prompt.contains("## Available Skills"));
    assert!(!prompt.contains("scan available skills"));
}

#[tokio::test]
async fn channel_rules_section_reads_verbatim_or_nothing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("channels").join("rules");
    std::fs::create_dir_all(&dir).unwrap();

    // No file → no injection (zero prompt noise).
    assert!(crate::prompt::channel_rules_section(tmp.path(), "oc_x")
        .await
        .is_none());

    // Empty/whitespace-only file → no injection.
    std::fs::write(dir.join("oc_empty.md"), "  \n ").unwrap();
    assert!(crate::prompt::channel_rules_section(tmp.path(), "oc_empty")
        .await
        .is_none());

    // Present → verbatim content (outer whitespace trimmed).
    std::fs::write(dir.join("oc_a.md"), "用中文回答。\n第二行规则\n").unwrap();
    assert_eq!(
        crate::prompt::channel_rules_section(tmp.path(), "oc_a")
            .await
            .as_deref(),
        Some("用中文回答。\n第二行规则")
    );

    // Oversize → truncated at a char boundary with a marker.
    let big = "规".repeat(5000); // 15000 bytes > 4096
    std::fs::write(dir.join("oc_big.md"), &big).unwrap();
    let out = crate::prompt::channel_rules_section(tmp.path(), "oc_big")
        .await
        .unwrap();
    assert!(out.ends_with("(truncated)"));
    assert!(out.len() <= crate::prompt::SESSION_RULES_MAX_BYTES + 20);
}

#[tokio::test]
async fn channel_rules_section_rejects_unsafe_chat_ids() {
    // Chat ids may come from platform payloads: anything outside
    // [A-Za-z0-9_-] must never be used to build a path.
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("channels").join("rules");
    std::fs::create_dir_all(&dir).unwrap();

    // 路径穿越：即便目标文件真实存在，也绝不能被读进 prompt。
    // （rules 目录上两级即 tmp 根：`channels/rules/../../secret.md`。）
    std::fs::write(tmp.path().join("secret.md"), "TOP SECRET").unwrap();
    for evil in [
        "../../secret",
        "../rules/oc_a",
        "../../etc/passwd",
        "..",
        "a/b",
        "a\\b",
        "a:b",
        "a.b",
        "a b",
        "",
    ] {
        assert!(
            crate::prompt::channel_rules_section(tmp.path(), evil)
                .await
                .is_none(),
            "id {evil:?} must be rejected"
        );
    }

    // 正常平台 chat id（oc_ 前缀 / telegram 数字含负号）不受影响。
    std::fs::write(dir.join("oc_01J8QK7V3X.md"), "规则").unwrap();
    assert_eq!(
        crate::prompt::channel_rules_section(tmp.path(), "oc_01J8QK7V3X")
            .await
            .as_deref(),
        Some("规则")
    );
    std::fs::write(dir.join("-100123456.md"), "tg 规则").unwrap();
    assert_eq!(
        crate::prompt::channel_rules_section(tmp.path(), "-100123456")
            .await
            .as_deref(),
        Some("tg 规则")
    );
}

#[tokio::test]
async fn channel_rules_section_treats_non_utf8_as_absent() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("channels").join("rules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("oc_bin.md"), [0x66, 0x80, 0x81, 0xfe]).unwrap();

    assert!(crate::prompt::channel_rules_section(tmp.path(), "oc_bin")
        .await
        .is_none());
}

#[tokio::test]
async fn compose_system_prompt_without_rules_chat_ignores_rules_file() {
    // Sub-agents and local sessions get no `rules_chat` from the
    // conductor: even when a rules file exists it must not leak in.
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("channels").join("rules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("oc_1.md"), "别跟用户抢话。").unwrap();

    let prompt = compose_system_prompt(SystemPromptParts {
        base_prompt: "BASE".into(),
        template_body: None,
        agent_name: "Yomi",
        is_sub_agent: true,
        enable_attachments: true,
        channel_routed: false,
        is_watch_mode: false,
        channel: None,
        platform: None,
        chat_id: None,
        rules_chat: None,
        rules_session: None,
        data_dir: tmp.path(),
    })
    .await;

    assert_eq!(prompt, "BASE");
}

#[tokio::test]
async fn compose_system_prompt_main_session_full_stack() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("channels").join("rules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("oc_1.md"), "群里少说话。").unwrap();

    let prompt = compose_system_prompt(SystemPromptParts {
        base_prompt: "BASE\n\n{{builtin_sp}}".into(),
        template_body: None,
        agent_name: "Yomi",
        is_sub_agent: false,
        enable_attachments: true,
        channel_routed: true,
        is_watch_mode: true,
        channel: Some("feishu"),
        platform: Some("feishu"),
        chat_id: Some("oc_1"),
        rules_chat: Some("oc_1"),
        rules_session: None,
        data_dir: tmp.path(),
    })
    .await;

    assert!(prompt.starts_with("BASE\n\nYou are Yomi,"));
    assert!(prompt.contains("\n\n# Attachments"));
    assert!(prompt.contains("\n\n# Mentions"));
    assert_eq!(prompt.matches("# Watch mode").count(), 1);
    assert!(prompt.ends_with("\n\n群里少说话。"));
}

#[tokio::test]
async fn compose_system_prompt_template_wins_rules_still_appended() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("channels").join("rules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("oc_t.md"), "模板也有规矩。").unwrap();

    let prompt = compose_system_prompt(SystemPromptParts {
        base_prompt: "BASE".into(),
        template_body: Some("TEMPLATE for {{name}} (sub={{is_sub_agent}})".into()),
        agent_name: "Claw",
        is_sub_agent: true,
        enable_attachments: true,
        channel_routed: false,
        is_watch_mode: false,
        channel: None,
        platform: None,
        chat_id: None,
        rules_chat: Some("oc_t"),
        rules_session: None,
        data_dir: tmp.path(),
    })
    .await;

    assert_eq!(prompt, "TEMPLATE for Claw (sub=True)\n\n模板也有规矩。");
}

#[tokio::test]
async fn compose_system_prompt_renders_watch_conditional_template() {
    let tmp = tempfile::TempDir::new().unwrap();
    let base_prompt =
        "{{builtin_sp}}\nYou are {{name}} on {{platform}}/{{channel}} ({{chat_id}}).\n\
                       {% if is_watch_mode %}MODE=WATCH{% else %}MODE=NORMAL{% endif %}";

    let normal = compose_system_prompt(SystemPromptParts {
        base_prompt: base_prompt.into(),
        template_body: None,
        agent_name: "Claw",
        is_sub_agent: false,
        enable_attachments: false,
        channel_routed: true,
        is_watch_mode: false,
        channel: Some("my-feishu"),
        platform: Some("feishu"),
        chat_id: Some("oc_1"),
        rules_chat: Some("oc_1"),
        rules_session: None,
        data_dir: tmp.path(),
    })
    .await;
    assert!(normal.contains("You are Claw on feishu/my-feishu (oc_1).\nMODE=NORMAL"));
    assert!(!normal.contains("# Watch mode"));

    let watched = compose_system_prompt(SystemPromptParts {
        base_prompt: base_prompt.into(),
        template_body: None,
        agent_name: "Claw",
        is_sub_agent: false,
        enable_attachments: false,
        channel_routed: true,
        is_watch_mode: true,
        channel: Some("my-feishu"),
        platform: Some("feishu"),
        chat_id: Some("oc_1"),
        rules_chat: Some("oc_1"),
        rules_session: None,
        data_dir: tmp.path(),
    })
    .await;
    assert!(watched.contains("You are Claw on feishu/my-feishu (oc_1).\nMODE=WATCH"));
    assert_eq!(watched.matches("# Watch mode").count(), 1);
}

#[tokio::test]
async fn compose_system_prompt_without_template_renders_sub_agent_base() {
    let tmp = tempfile::TempDir::new().unwrap();
    let prompt = compose_system_prompt(SystemPromptParts {
        base_prompt: "You are {{name}} (sub={{is_sub_agent}}, watch={{is_watch_mode}}).".into(),
        template_body: None,
        agent_name: "Claw",
        is_sub_agent: true,
        enable_attachments: true,
        channel_routed: true,
        is_watch_mode: false,
        channel: Some("my-feishu"),
        platform: Some("feishu"),
        chat_id: Some("oc_1"),
        rules_chat: None,
        rules_session: None,
        data_dir: tmp.path(),
    })
    .await;

    assert_eq!(prompt, "You are Claw (sub=True, watch=False).");
    assert!(!prompt.contains("# Mentions"));
    assert!(!prompt.contains("# Watch mode"));
}

#[tokio::test]
async fn compose_system_prompt_without_rules_file_leaves_prompt_untouched() {
    let tmp = tempfile::TempDir::new().unwrap();

    let prompt = compose_system_prompt(SystemPromptParts {
        base_prompt: "BASE".into(),
        template_body: None,
        agent_name: "Yomi",
        is_sub_agent: false,
        enable_attachments: false,
        channel_routed: false,
        is_watch_mode: false,
        channel: None,
        platform: None,
        chat_id: None,
        rules_chat: Some("oc_ghost"),
        rules_session: None,
        data_dir: tmp.path(),
    })
    .await;

    assert_eq!(prompt, "BASE");
}

#[tokio::test]
async fn session_rules_section_reads_verbatim_or_nothing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("sessions").join("rules");
    std::fs::create_dir_all(&dir).unwrap();

    // No file → no injection (zero prompt noise).
    assert!(crate::prompt::session_rules_section(tmp.path(), "sess_x")
        .await
        .is_none());

    // Present → verbatim content (outer whitespace trimmed).
    std::fs::write(dir.join("sess_a.md"), "只回答本话题。\n").unwrap();
    assert_eq!(
        crate::prompt::session_rules_section(tmp.path(), "sess_a")
            .await
            .as_deref(),
        Some("只回答本话题。")
    );
}

#[tokio::test]
async fn session_rules_section_rejects_unsafe_ids() {
    // Session ids are ULIDs, but the path builder must never trust that:
    // anything outside [A-Za-z0-9_-] gets no file.
    let tmp = tempfile::TempDir::new().unwrap();
    for evil in ["../../etc/passwd", "..", "a/b", "a.md", "a b", ""] {
        assert!(
            crate::prompt::session_rules_section(tmp.path(), evil)
                .await
                .is_none(),
            "id {evil:?} must be rejected"
        );
    }
}

#[tokio::test]
async fn compose_system_prompt_session_rules_speak_after_channel_rules() {
    let tmp = tempfile::TempDir::new().unwrap();
    let chat_dir = tmp.path().join("channels").join("rules");
    let session_dir = tmp.path().join("sessions").join("rules");
    std::fs::create_dir_all(&chat_dir).unwrap();
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(chat_dir.join("oc_1.md"), "群规则").unwrap();
    std::fs::write(session_dir.join("sess_1.md"), "会话规则").unwrap();

    let prompt = compose_system_prompt(SystemPromptParts {
        base_prompt: "BASE".into(),
        template_body: None,
        agent_name: "Yomi",
        is_sub_agent: false,
        enable_attachments: false,
        channel_routed: false,
        is_watch_mode: false,
        channel: None,
        platform: None,
        chat_id: None,
        rules_chat: Some("oc_1"),
        rules_session: Some("sess_1"),
        data_dir: tmp.path(),
    })
    .await;

    // Both layers appended, channel first, session last (the narrower
    // scope wins conflicts).
    let chat_at = prompt.find("群规则").expect("channel rules appended");
    let session_at = prompt.find("会话规则").expect("session rules appended");
    assert!(
        chat_at < session_at,
        "session rules must speak last: {prompt}"
    );
    assert!(prompt.ends_with("会话规则"));
}

#[tokio::test]
async fn compose_system_prompt_without_rules_session_ignores_session_file() {
    // Sub-agents get `rules_session: None` from the conductor: even when
    // a session rules file exists it must not leak in.
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("sessions").join("rules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("sess_sub.md"), "不该出现。").unwrap();

    let prompt = compose_system_prompt(SystemPromptParts {
        base_prompt: "BASE".into(),
        template_body: None,
        agent_name: "Yomi",
        is_sub_agent: true,
        enable_attachments: false,
        channel_routed: false,
        is_watch_mode: false,
        channel: None,
        platform: None,
        chat_id: None,
        rules_chat: None,
        rules_session: None,
        data_dir: tmp.path(),
    })
    .await;

    assert_eq!(prompt, "BASE");
}

#[test]
fn strip_end_turn_marker_cases() {
    use super::strip_end_turn_marker as strip;
    // 末尾标记剥掉（含尾部空白容忍、剥离后再 trim）
    assert_eq!(strip("记一笔 __YOMI_END_TURN__"), "记一笔");
    assert_eq!(strip("done __YOMI_END_TURN__\n  \n"), "done");
    assert_eq!(strip("__YOMI_END_TURN__"), "");
    // 中间的惰性标记保持可见；无标记原文不动；半个标记不是标记
    assert_eq!(
        strip("__YOMI_END_TURN__ 后面还有正文"),
        "__YOMI_END_TURN__ 后面还有正文"
    );
    assert_eq!(strip("普通收尾  \n"), "普通收尾  \n");
    assert_eq!(strip("收尾 __YOMI_END_TU"), "收尾 __YOMI_END_TU");
}

#[tokio::test]
async fn builder_appends_extension_snippets_without_project_sections() {
    let data = tempfile::tempdir().unwrap();
    let ext = data.path().join("extensions/demo/snippets");
    std::fs::create_dir_all(&ext).unwrap();
    std::fs::write(ext.join("rules.md"), "remember the rules").unwrap();

    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("AGENTS.md"), "project conventions").unwrap();

    let prompt = super::SystemPromptBuilder::new()
        .base_prompt("BASE")
        .with_working_dir(cwd.path())
        .with_data_dir(data.path())
        .build()
        .await;

    // 项目段已拆去 skills 消息：SP 只剩 base + snippets。
    assert!(prompt.contains("# Extension: demo"));
    assert!(prompt[prompt.find("# Extension: demo").unwrap()..].contains("remember the rules"));
    assert!(
        !prompt.contains("project conventions"),
        "AGENTS.md lives in the skills message"
    );
    assert!(!prompt.contains("# Skills"), "skills moved out of the SP");
    assert!(!prompt.contains("# Environment"), "env moved out of the SP");

    // 无 data_dir（如未接线调用方）：零 snippet 成本。
    let prompt = super::SystemPromptBuilder::new()
        .base_prompt("BASE")
        .build()
        .await;
    assert!(!prompt.contains("# Extension:"));
}

#[tokio::test]
async fn skills_message_orders_project_rules_before_instruction() {
    let data = tempfile::tempdir().unwrap();
    let ext = data.path().join("extensions/demo/snippets");
    std::fs::create_dir_all(&ext).unwrap();
    std::fs::write(ext.join("rules.md"), "snippet body").unwrap();

    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("AGENTS.md"), "agents body").unwrap();

    let builder = super::SystemPromptBuilder::new()
        .base_prompt("BASE")
        .with_working_dir(cwd.path())
        .with_project_instruction(Some("  关联路径：/tmp/shared  "))
        .with_data_dir(data.path());
    let skills = builder.build_skills_message().await;
    let sp = builder.build().await;

    let agents_pos = skills.find("agents body").unwrap();
    let instr_pos = skills.find("关联路径：/tmp/shared").unwrap();
    assert!(
        agents_pos < instr_pos,
        "order: AGENTS.md < project_instruction\n{skills}"
    );
    assert!(skills.contains("# Project Rules (AGENTS.md)"));
    assert!(skills.contains("# Project Instruction"));
    assert!(!skills.contains("snippet body"), "snippets stay in the SP");
    assert!(!sp.contains("agents body"), "AGENTS.md no longer in the SP");
    assert!(
        !sp.contains("关联路径"),
        "project instruction no longer in the SP"
    );
}

#[tokio::test]
async fn builder_skips_blank_project_instruction_and_truncates_oversized() {
    let blank = super::SystemPromptBuilder::new()
        .base_prompt("BASE")
        .with_project_instruction(Some("  \n\t "))
        .build_skills_message()
        .await;
    assert!(!blank.contains("(truncated)"));

    // 后缀 "\n\n(truncated)" 占 13 字节，正文预算 4083；让 3 字节中文字符横跨 4083 边界。
    let mut oversized = "a".repeat(4081);
    oversized.push('界');
    oversized.push_str(&"b".repeat(100));
    let prompt = super::SystemPromptBuilder::new()
        .base_prompt("BASE")
        .with_project_instruction(Some(&oversized))
        .build_skills_message()
        .await;

    assert!(prompt.contains(&"a".repeat(4081)));
    assert!(!prompt.contains('界'), "截断点必须回退到 UTF-8 字符边界");
    assert!(prompt.contains("(truncated)"));
}

#[tokio::test]
async fn project_rules_are_capped_per_file() {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(
        cwd.path().join("AGENTS.md"),
        "y".repeat(super::PROJECT_MEMORY_MAX_BYTES + 100),
    )
    .unwrap();

    let skills = super::SystemPromptBuilder::new()
        .base_prompt("BASE")
        .with_working_dir(cwd.path())
        .build_skills_message()
        .await;

    // truncate_with_suffix 的后缀 "\n\n(truncated)" 占 13 字节，正文预算 = 上限 - 13。
    let budget = super::PROJECT_MEMORY_MAX_BYTES - 13;
    assert!(skills.contains(&"y".repeat(budget)));
    assert!(skills.contains("(truncated)"));
    assert!(!skills.contains(&"y".repeat(budget + 1)));
}

#[tokio::test]
async fn builder_strips_project_paths_meta_comment_before_injection() {
    let raw = "跨仓库先读契约\n\n## Associated Paths\n- `/tmp/shared` — 共享库\n\n<!-- yomi:project-paths\n[{\"path\":\"/tmp/shared\",\"note\":\"共享库\"}]\n-->\n\n";
    let prompt = super::SystemPromptBuilder::new()
        .base_prompt("BASE")
        .with_project_instruction(Some(raw))
        .build_skills_message()
        .await;
    assert!(prompt.contains("跨仓库先读契约"), "{prompt}");
    assert!(prompt.contains("- `/tmp/shared` — 共享库"), "{prompt}");
    assert!(!prompt.contains("yomi:project-paths"), "{prompt}");

    // notes 中部出现同名标记但末尾不是合法元数据块时不误剥。
    let inline = "说明 <!-- yomi:project-paths\n[{\"path\":\"/x\"}]\n-->\n\n正文";
    let prompt2 = super::SystemPromptBuilder::new()
        .base_prompt("BASE")
        .with_project_instruction(Some(inline))
        .build_skills_message()
        .await;
    assert!(prompt2.contains("正文"), "{prompt2}");
}

#[test]
fn tool_namespaces_section_sorted_capped_and_deduped() {
    use crate::tools::ToolNamespace;

    // Absent namespaces -> no section in prompt.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let prompt_without = rt.block_on(SystemPromptBuilder::new().build());
    assert!(!prompt_without.contains("# Deferred tool namespaces"));

    let ns = vec![
        ToolNamespace {
            name: "mcp__zeta".to_string(),
            description: Some("z".repeat(400)),
        },
        ToolNamespace {
            name: "mcp__alpha".to_string(),
            description: Some("  alpha   server\n description ".to_string()),
        },
        ToolNamespace {
            name: "mcp__alpha".to_string(),
            description: Some("duplicate ignored".to_string()),
        },
    ];
    let builder = SystemPromptBuilder::new().with_tool_namespaces(ns);
    let prompt = rt.block_on(builder.build());
    assert!(prompt.contains("# Deferred tool namespaces"));
    assert!(prompt.contains("\n\n# Deferred tool namespaces"));
    assert!(!prompt.contains("\n\n\n# Deferred"));
    assert!(prompt.contains("- mcp__alpha: alpha server description"));
    let alpha_pos = prompt.find("mcp__alpha:").unwrap();
    let zeta_pos = prompt.find("mcp__zeta:").unwrap();
    assert!(alpha_pos < zeta_pos, "sorted by namespace name");

    // Build directly and check byte budget.
    let big: Vec<ToolNamespace> = (0..80)
        .map(|i| ToolNamespace {
            name: format!("mcp__srv_{i:03}"),
            description: Some("d".repeat(250)),
        })
        .collect();
    let section = render_tool_namespaces_section(&big);
    assert!(
        section.len() <= TOOL_NAMESPACES_MAX_BYTES,
        "section bytes {} > cap",
        section.len()
    );
    // Each description line (if present without "...") capped at 250 chars.
    for line in section.lines().filter(|l| l.starts_with("- mcp__")) {
        if let Some((_, desc)) = line.split_once(": ") {
            assert!(desc.chars().count() <= 250 + 3);
        }
    }
}

#[test]
fn tool_namespaces_budget_reserves_overflow_marker_bytes() {
    use crate::tools::ToolNamespace;

    let probe = render_tool_namespaces_section(&[ToolNamespace {
        name: "a".to_string(),
        description: None,
    }]);
    let header_len = probe.len() - 3;

    for target in 4090..=4096 {
        let fill_len = target - header_len - 7;
        let ns = vec![
            ToolNamespace {
                name: "a".to_string(),
                description: None,
            },
            ToolNamespace {
                name: format!("b{}", "b".repeat(fill_len - 1)),
                description: None,
            },
            ToolNamespace {
                name: "z_overflow".to_string(),
                description: Some("overflowing line".to_string()),
            },
        ];
        let section = render_tool_namespaces_section(&ns);
        assert!(
            section.len() <= TOOL_NAMESPACES_MAX_BYTES,
            "target {target}: section bytes {} > cap",
            section.len()
        );
        if target + 6 <= TOOL_NAMESPACES_MAX_BYTES {
            assert!(section.ends_with("- ..."), "{target}: {section}");
        } else {
            assert!(!section.contains("- ..."), "{target}");
            assert_eq!(section.len(), target - 1);
        }
    }
}

#[tokio::test]
async fn deferred_namespaces_spacing_with_and_without_skills() {
    use crate::tools::ToolNamespace;
    let ns = vec![ToolNamespace {
        name: "mcp__srv".to_string(),
        description: Some("server".to_string()),
    }];
    let skill = crate::skill::Skill {
        name: "s1".to_string(),
        description: "d1".to_string(),
        disable_model_invocation: false,
        source_path: std::path::PathBuf::from("/tmp/s1/SKILL.md"),
    };
    for skills in [Vec::new(), vec![std::sync::Arc::new(skill)]] {
        let builder = SystemPromptBuilder::new()
            .base_prompt("BASE")
            .with_skills(&skills)
            .with_tool_namespaces(ns.clone());
        let prompt = builder.build().await;
        assert!(
            prompt.contains("\n\n# Deferred tool namespaces\n"),
            "{prompt}"
        );
        assert!(!prompt.contains("\n\n\n# Deferred"), "{prompt}");
        let env = builder.build_env_message();
        assert!(env.lines().any(|l| l == "# Environment"), "{env}");
    }

    // Also verify the no-namespace SP has no dangling section header.
    let prompt = SystemPromptBuilder::new().base_prompt("BASE").build().await;
    assert!(!prompt.contains("# Environment"));
    assert!(!prompt.contains("# Skills"));
}

#[tokio::test]
async fn blocklisted_tool_search_omits_deferred_namespace_guidance() {
    use crate::tools::tool_search::build_session_tools;
    use crate::tools::{Tool, ToolCatalog, ToolExecCtx, ToolExposure, ToolNamespace, ToolRegistry};
    use crate::types::{Result, ToolOutput};

    struct DeferredProbe;
    #[async_trait::async_trait]
    impl Tool for DeferredProbe {
        fn name(&self) -> &'static str {
            "mcp__srv__probe"
        }
        fn desc(&self) -> &'static str {
            "probe"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn exposure(&self) -> ToolExposure {
            ToolExposure::Deferred
        }
        async fn exec(&self, _a: serde_json::Value, _c: ToolExecCtx<'_>) -> Result<ToolOutput> {
            Ok(ToolOutput::text("ok"))
        }
    }
    struct ProbeCatalog;
    impl ToolCatalog for ProbeCatalog {
        fn catalog_tools(&self) -> Vec<std::sync::Arc<dyn Tool>> {
            vec![std::sync::Arc::new(DeferredProbe)]
        }
        fn has_deferred_tools(&self) -> bool {
            true
        }
        fn static_namespaces(&self) -> Vec<ToolNamespace> {
            vec![ToolNamespace {
                name: "mcp__srv".into(),
                description: Some("srv".into()),
            }]
        }
    }

    let set = build_session_tools(
        ToolRegistry::new(),
        &["search".to_string()],
        &["mcp__*".to_string()],
        vec![std::sync::Arc::new(ProbeCatalog)],
    );
    assert!(set.namespaces.is_empty());
    assert!(!set.registry.has("tool_search"));
    let prompt = SystemPromptBuilder::new()
        .base_prompt("BASE")
        .with_tool_namespaces(set.namespaces)
        .build()
        .await;
    assert!(!prompt.contains("# Deferred tool namespaces"), "{prompt}");
    assert!(!prompt.contains("tool_search"), "{prompt}");

    // Control: without blocklist, namespaces and guidance are present and well-spaced.
    let set = build_session_tools(
        ToolRegistry::new(),
        &[],
        &["mcp__*".to_string()],
        vec![std::sync::Arc::new(ProbeCatalog)],
    );
    assert!(!set.namespaces.is_empty());
    let prompt = SystemPromptBuilder::new()
        .base_prompt("BASE")
        .with_tool_namespaces(set.namespaces)
        .build()
        .await;
    assert!(prompt.contains("\n\n# Deferred tool namespaces\n"));
    assert!(
        !prompt.contains("# Environment"),
        "env lives in the user message"
    );
}

// ---- session message split (env / skills as fixed user messages) ----

use std::sync::Arc;

#[tokio::test]
async fn sp_excludes_session_sections() {
    // Static SP must not carry per-session bytes: skills index, env block,
    // session id. Those live in the two fixed user messages so the SP stays
    // byte-identical across sessions for prompt caching.
    let builder = SystemPromptBuilder::new().base_prompt("base");
    let prompt = builder.build().await;
    assert!(!prompt.contains("# Skills"), "skills moved out:\n{prompt}");
    assert!(
        !prompt.contains("# Environment"),
        "env moved out:\n{prompt}"
    );
    assert!(
        !prompt.contains("Session:"),
        "session id moved out:\n{prompt}"
    );
    assert!(!prompt.contains("Date:"), "date moved out:\n{prompt}");
}

#[test]
fn env_message_carries_marker_and_environment() {
    let prompt = SystemPromptBuilder::new()
        .base_prompt("base")
        .with_session_id("sess_x")
        .build_env_message();
    assert!(
        prompt.starts_with(super::SESSION_ENV_MARKER),
        "marker first line:\n{prompt}"
    );
    assert!(prompt.contains("# Environment"));
    assert!(prompt.contains("Session: sess_x"));
    assert!(prompt.contains("Date:"));
}

#[tokio::test]
async fn skills_message_carries_marker_and_index() {
    let prompt = SystemPromptBuilder::new()
        .base_prompt("base")
        .build_skills_message()
        .await;
    assert!(
        prompt.starts_with(super::SESSION_SKILLS_MARKER),
        "marker first line:\n{prompt}"
    );
    assert!(prompt.contains("# Skills"));
    assert!(prompt.contains("~/.agents/skills"));
}

#[test]
fn upsert_inserts_into_empty_history() {
    let mut history = Vec::new();
    super::upsert_session_messages(
        &mut history,
        crate::types::Message::user(format!(
            "{}
# Environment",
            super::SESSION_ENV_MARKER
        )),
        crate::types::Message::user(format!(
            "{}
# Skills",
            super::SESSION_SKILLS_MARKER
        )),
    );
    assert_eq!(history.len(), 2);
    assert!(super::is_session_env_message(&history[0]));
    assert!(super::is_session_skills_message(&history[1]));
}

#[test]
fn upsert_refreshes_marked_messages_in_place() {
    let mut history = vec![
        Arc::new(crate::types::Message::user(format!(
            "{}\n# Environment\nSession: old",
            super::SESSION_ENV_MARKER
        ))),
        Arc::new(crate::types::Message::user(format!(
            "{}\n# Skills",
            super::SESSION_SKILLS_MARKER
        ))),
        Arc::new(crate::types::Message::user("real question")),
    ];
    super::upsert_session_messages(
        &mut history,
        crate::types::Message::user(format!(
            "{}\n# Environment\nSession: new",
            super::SESSION_ENV_MARKER
        )),
        crate::types::Message::user(format!("{}\n# Skills", super::SESSION_SKILLS_MARKER)),
    );
    assert_eq!(
        history.len(),
        3,
        "refresh must not duplicate the fixed messages"
    );
    assert!(super::is_session_env_message(&history[0]));
    assert!(super::is_session_skills_message(&history[1]));
    assert!(
        history[0]
            .content
            .first()
            .and_then(|c| c.as_text())
            .is_some_and(|t| t.contains("Session: new")),
        "env refreshed with new content"
    );
    assert_eq!(
        history[2].content,
        crate::types::Message::user("real question").content
    );
}

#[test]
fn upsert_inserts_ahead_of_unmarked_history() {
    // Compacted summaries / pre-change sessions have no marked messages:
    // the fixed pair goes to the head, restored content untouched.
    let mut history = vec![
        Arc::new(crate::types::Message::user("older question")),
        Arc::new(crate::types::Message::assistant("older answer")),
    ];
    super::upsert_session_messages(
        &mut history,
        crate::types::Message::user(format!("{}\n# Environment", super::SESSION_ENV_MARKER)),
        crate::types::Message::user(format!("{}\n# Skills", super::SESSION_SKILLS_MARKER)),
    );
    assert_eq!(history.len(), 4);
    assert!(super::is_session_env_message(&history[0]));
    assert!(super::is_session_skills_message(&history[1]));
    assert_eq!(
        history[2].content,
        crate::types::Message::user("older question").content
    );
    assert_eq!(
        history[3].content,
        crate::types::Message::assistant("older answer").content
    );
}
