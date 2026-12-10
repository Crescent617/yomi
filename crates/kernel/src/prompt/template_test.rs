use super::*;

fn render_str(source: &str, ctx: &SpTemplateContext<'_>, data_dir: &Path) -> String {
    render(source, ctx.clone(), data_dir)
}

#[test]
fn plain_text_passes_through_without_parsing() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = SpTemplateContext::new("Claw");
    let text = "You are a bespoke assistant. JSON: {\"a\": 1}";
    assert_eq!(render_str(text, &ctx, tmp.path()), text);
    assert!(validate(text).is_ok());
}

#[test]
fn name_placeholder_supports_both_spaced_and_compact_forms() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = SpTemplateContext::new("Claw");
    assert_eq!(
        render_str("You are {{name}} / {{ name }}.", &ctx, tmp.path()),
        "You are Claw / Claw."
    );
}

#[test]
fn watch_mode_conditional_selects_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let tpl = "{% if is_watch_mode %}观察 {{ chat_id }}{% else %}正常对话{% endif %}";
    let mut ctx = SpTemplateContext::new("Yomi");
    assert_eq!(render_str(tpl, &ctx, tmp.path()), "正常对话");

    ctx.is_watch_mode = true;
    ctx.chat_id = "oc_1";
    assert_eq!(render_str(tpl, &ctx, tmp.path()), "观察 oc_1");
}

#[test]
fn empty_string_channel_vars_are_falsy() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = SpTemplateContext::new("Yomi");
    let tpl = "{% if chat_id %}{{ platform }}:{{ chat_id }}{% else %}local{% endif %}";
    assert_eq!(render_str(tpl, &ctx, tmp.path()), "local");
}

#[test]
fn builtin_sp_is_rendered_for_current_context() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = SpTemplateContext::new("Claw");
    ctx.enable_attachments = true;
    let local = render_str("{{ builtin_sp }}", &ctx, tmp.path());
    assert!(local.starts_with("You are Claw,"), "{local}");
    assert!(!local.contains("{{"), "{local}");
    assert!(!local.contains("{%"), "{local}");
    assert!(local.contains("# Attachments"), "{local}");
    assert!(!local.contains("# Mentions"), "{local}");
    assert!(!local.contains("# Watch mode"), "{local}");

    ctx.is_watch_mode = true;
    ctx.channel_routed = true;
    ctx.channel = "feishu";
    ctx.chat_id = "oc_1";
    let watched = render_str("{{ builtin_sp }}", &ctx, tmp.path());
    assert!(watched.contains("# Mentions"), "{watched}");
    assert!(watched.contains("# Watch mode"), "{watched}");
    assert!(
        watched.contains("chat `oc_1` on channel `feishu`"),
        "{watched}"
    );
}

#[test]
fn builtin_sp_inside_included_fragment_is_rendered() {
    let tmp = tempfile::tempdir().unwrap();
    let prompts = tmp.path().join("prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::write(prompts.join("base.md"), "PREFIX\n{{builtin_sp}}").unwrap();

    let mut ctx = SpTemplateContext::new("Claw");
    ctx.enable_attachments = true;
    let out = render_str("{% include \"base.md\" %}", &ctx, tmp.path());
    assert!(out.starts_with("PREFIX\nYou are Claw,"), "{out}");
    assert!(out.contains("# Attachments"), "{out}");
    assert!(!out.contains("{{"), "{out}");
    assert!(!out.contains("{%"), "{out}");
}

#[test]
fn markdown_and_mentions_are_not_html_escaped() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = SpTemplateContext::new("Yomi & Co <x>");
    let out = render_str("{{ name }} <@ou_1>", &ctx, tmp.path());
    assert_eq!(out, "Yomi & Co <x> <@ou_1>");
}

#[test]
fn include_reads_from_prompts_dir_and_supports_nesting() {
    let tmp = tempfile::tempdir().unwrap();
    let prompts = tmp.path().join("prompts");
    std::fs::create_dir_all(prompts.join("sub")).unwrap();
    std::fs::write(prompts.join("sub/inner.md"), "内层 {{ name }}").unwrap();
    std::fs::write(
        prompts.join("outer.md"),
        "外层[{% include \"sub/inner.md\" %}]",
    )
    .unwrap();

    let ctx = SpTemplateContext::new("Claw");
    let out = render_str("{% include \"outer.md\" %}", &ctx, tmp.path());
    assert_eq!(out, "外层[内层 Claw]");
}

#[test]
fn include_rejects_traversal_and_falls_back_to_builtin() {
    let tmp = tempfile::tempdir().unwrap();
    let prompts = tmp.path().join("prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::write(tmp.path().join("config.toml"), "secret = 1").unwrap();

    let ctx = SpTemplateContext::new("Claw");
    for bad in ["../config.toml", "/etc/hosts", "./x.md", "sub/../x.md"] {
        let out = render_str(&format!("{{% include \"{bad}\" %}}"), &ctx, tmp.path());
        assert!(
            out.starts_with("You are Claw,"),
            "{bad} must fall back: {out}"
        );
        assert!(!out.contains("secret"), "{bad} leaked secret");
    }
}

#[cfg(unix)]
#[test]
fn include_rejects_symlink_escaping_prompts_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let prompts = tmp.path().join("prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    let outside = tmp.path().join("outside.md");
    std::fs::write(&outside, "outside secret").unwrap();
    std::os::unix::fs::symlink(&outside, prompts.join("link.md")).unwrap();

    let ctx = SpTemplateContext::new("Claw");
    let out = render_str("{% include \"link.md\" %}", &ctx, tmp.path());
    assert!(out.starts_with("You are Claw,"), "{out}");
    assert!(!out.contains("outside secret"), "{out}");
}

#[test]
fn include_rejects_oversized_file() {
    let tmp = tempfile::tempdir().unwrap();
    let prompts = tmp.path().join("prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::write(prompts.join("big.md"), "x".repeat(64 * 1024 + 1)).unwrap();

    let ctx = SpTemplateContext::new("Claw");
    let out = render_str("{% include \"big.md\" %}", &ctx, tmp.path());
    assert!(out.starts_with("You are Claw,"), "{out}");
}

#[test]
fn syntax_error_is_caught_by_validate_and_render_falls_back() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = SpTemplateContext::new("Claw");
    let bad = "{% if is_watch_mode %}unclosed";
    let err = validate(bad).unwrap_err();
    assert!(err.contains("invalid Jinja template"), "{err}");
    assert!(render_str(bad, &ctx, tmp.path()).starts_with("You are Claw,"));
}

#[test]
fn runaway_loop_is_stopped_by_fuel() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = SpTemplateContext::new("Claw");
    let out = render_str(
        "{% for i in range(1000000) %}x{% endfor %}",
        &ctx,
        tmp.path(),
    );
    assert!(out.starts_with("You are Claw,"), "{out}");
}
