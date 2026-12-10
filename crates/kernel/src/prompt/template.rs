//! System prompt 模板渲染（`[agent].system_prompt` 与子代理 `ROLE.md`）。
//!
//! 不含 `{{` / `{%` / `{#` 的纯文本原样直通，零解析开销。含标签时按
//! Jinja2 渲染：`{% include %}` 只从 `<data_dir>/prompts/` 读取（拒绝
//! 路径穿越、符号链接逃逸与超大文件），`fuel` 限制单次渲染步数。

use std::borrow::Cow;
use std::path::{Component, Path};

use minijinja::{AutoEscape, Environment, Error, ErrorKind};
use serde::Serialize;

/// 单次渲染的指令步数上限：失控循环快速失败，不拖住会话 spawn。
const RENDER_FUEL: u64 = 50_000;
/// `{% include %}` 单文件上限。
const MAX_INCLUDE_BYTES: u64 = 64 * 1024;
/// 模板名片段长度上限。
const MAX_TEMPLATE_NAME_BYTES: usize = 256;

/// SP 模板上下文。字符串变量缺省给 `""`，`{% if chat_id %}` 对非通道
/// 会话自然为 false。
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SpTemplateContext<'a> {
    pub name: &'a str,
    /// 已替换 `{{name}}` 的内置 SP：`{{ builtin_sp }}` 直接输出可用，
    /// 不依赖 Jinja 对变量值的二次求值。
    pub builtin_sp: Cow<'a, str>,
    pub is_watch_mode: bool,
    pub is_sub_agent: bool,
    pub channel_routed: bool,
    pub enable_attachments: bool,
    pub channel: &'a str,
    pub platform: &'a str,
    pub chat_id: &'a str,
}

impl<'a> SpTemplateContext<'a> {
    pub fn new(name: &'a str) -> Self {
        Self {
            name,
            builtin_sp: Cow::Borrowed(""),
            is_watch_mode: false,
            is_sub_agent: false,
            channel_routed: false,
            enable_attachments: false,
            channel: "",
            platform: "",
            chat_id: "",
        }
    }
}

/// 是否含 Jinja 标签：纯文本（含单个 `{` 的 JSON/Markdown）走快路径。
pub(crate) fn has_template_tags(source: &str) -> bool {
    source.contains("{{") || source.contains("{%") || source.contains("{#")
}

/// 配置/模板保存校验门（启动 / reload / 写盘共用）：只编译模板语法，
/// 不读盘——`{% include %}` 目标在渲染时才解析，允许先写模板再补片段。
pub(crate) fn validate(source: &str) -> Result<(), String> {
    if !has_template_tags(source) {
        return Ok(());
    }
    base_env(Path::new(""))
        .template_from_str(source)
        .map(|_| ())
        .map_err(|e| format!("invalid Jinja template: {e}"))
}

/// 渲染 SP 模板；运行期错误（如 include 文件事后被删）回退内置 SP 并记
/// warn，不静默给出空 prompt。
pub(crate) fn render(source: &str, mut ctx: SpTemplateContext<'_>, data_dir: &Path) -> String {
    if !has_template_tags(source) {
        return source.to_string();
    }
    let env = base_env(&data_dir.join("prompts"));
    // `{{builtin_sp}}` 暴露的是当前上下文下渲染好的内置 SP（而非含
    // `{% if %}` 的模板原文）；内层上下文置空 builtin_sp，杜绝自引用。
    // 引用可能只出现在 include 片段里，模板路径统一填充。
    ctx.builtin_sp = Cow::Owned(render_builtin(&env, &ctx));
    match env.render_str(source, minijinja::value::Serde(&ctx)) {
        Ok(rendered) => rendered,
        Err(e) => {
            tracing::warn!(error = %e, "system prompt template render failed; using builtin prompt");
            render_builtin(&env, &ctx)
        }
    }
}

/// 渲染内置 `sp.md`（`builtin_sp` 变量与运行期失败回退共用同一出口）。
fn render_builtin(env: &Environment<'_>, ctx: &SpTemplateContext<'_>) -> String {
    let mut inner = ctx.clone();
    inner.builtin_sp = Cow::Borrowed("");
    match env.render_str(
        crate::agent::DEFAULT_SYSTEM_PROMPT,
        minijinja::value::Serde(&inner),
    ) {
        Ok(rendered) => rendered,
        Err(e) => {
            tracing::warn!(error = %e, "builtin prompt template render failed");
            crate::agent::DEFAULT_SYSTEM_PROMPT.replace("{{name}}", ctx.name)
        }
    }
}

/// 每次渲染新建轻量环境：无全局锁、无缓存失效问题，构造成本相对一次
/// LLM 调用可忽略。关闭自动转义——SP 是 Markdown/纯文本，不能按 HTML 转义。
fn base_env(prompts_dir: &Path) -> Environment<'static> {
    let mut env = Environment::new();
    env.set_auto_escape_callback(|_| AutoEscape::None);
    env.set_fuel(Some(RENDER_FUEL));
    let prompts_dir = prompts_dir.to_path_buf();
    env.set_loader(move |name| load_fragment(&prompts_dir, name));
    env
}

/// 只从 `<data_dir>/prompts/` 读片段：拒绝绝对路径与 `..`/`.` 组件，
/// canonicalize 复核防符号链接逃逸（也避免把 `config.toml` 读进 prompt）。
fn load_fragment(root: &Path, name: &str) -> Result<Option<String>, Error> {
    let rel = Path::new(name);
    if name.is_empty()
        || name.len() > MAX_TEMPLATE_NAME_BYTES
        || !rel.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(Error::new(
            ErrorKind::BadInclude,
            format!("invalid prompt include path: {name:?}"),
        ));
    }
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error("resolve prompts dir", &e)),
    };
    let path = match root.join(rel).canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error("resolve prompt include", &e)),
    };
    if !path.starts_with(&root) {
        return Err(Error::new(
            ErrorKind::BadInclude,
            format!("prompt include escapes prompts dir: {name:?}"),
        ));
    }
    let meta = path
        .metadata()
        .map_err(|e| io_error("stat prompt include", &e))?;
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > MAX_INCLUDE_BYTES {
        return Err(Error::new(
            ErrorKind::BadInclude,
            format!("prompt include exceeds {MAX_INCLUDE_BYTES} bytes: {name:?}"),
        ));
    }
    std::fs::read_to_string(&path)
        .map(Some)
        .map_err(|e| io_error("read prompt include", &e))
}

fn io_error(action: &str, e: &std::io::Error) -> Error {
    Error::new(ErrorKind::BadInclude, format!("{action}: {e}"))
}

#[cfg(test)]
#[path = "template_test.rs"]
mod tests;
