//! Feishu message/card text extraction and rewriting (pure parsing layer).

use serde_json::json;
use std::fmt::Write as _;

/// Placeholder text Feishu ITSELF substitutes when a client can't render
/// a card (it shows up in message bodies read back from the API). This
/// is a platform-generated string we filter against — NOT our own copy;
/// do not translate or reword it.
pub(crate) const UPGRADE_CLIENT_NOTICE: &str = "请升级至最新版本客户端，以查看内容";

use crate::channels::feishu::FeishuAdapter;

impl FeishuAdapter {
    /// Extract display text and image keys from a history item in one
    /// pass: text messages get their content, posts get concatenated text
    /// runs, everything else becomes a `[msg_type]` placeholder; image
    /// keys come from `image` message bodies and post `img` runs.
    pub(crate) fn extract_history_content(item: &serde_json::Value) -> (String, Vec<String>) {
        let msg_type = item["msg_type"].as_str().unwrap_or("unknown");
        let content: serde_json::Value = item["body"]["content"]
            .as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let text = match msg_type {
            "text" => {
                let raw = content["text"].as_str().unwrap_or("");
                // 命令行保持原始形态交给下游过滤器（hub `is_command_text`
                // 只认 `@_user_N` 形态）——若先改写成中性契约，`@bot
                // /clear` 会漏过过滤进入历史（`/bind` 还会带出 session
                // id；2026-09-21 评审 Major）。判定与过滤分离：此处只
                // 负责"别提前换形"。
                if crate::channels::hub::command::is_command_text(raw) {
                    raw.to_string()
                } else {
                    rewrite_user_mention_keys(raw, item["mentions"].as_array())
                }
            }
            "post" => {
                let text = Self::extract_post_text(&content, item["mentions"].as_array());
                if text.is_empty() {
                    "[post]".to_string()
                } else {
                    text
                }
            }
            // Bot replies are cards — quoting one must yield its markdown
            // body, not a bare placeholder.
            "interactive" => {
                let text = Self::extract_card_text(&content);
                if text.is_empty() {
                    "[interactive]".to_string()
                } else {
                    text
                }
            }
            // Keep the sticker's file_key in context so it can be replied
            // with or fetched later.
            "sticker" => content["file_key"]
                .as_str()
                .map_or_else(|| "[sticker]".to_string(), |k| format!("[sticker: {k}]")),
            "file" | "audio" | "media" => Self::attachment_placeholder(msg_type, &content),
            other => format!("[{other}]"),
        };
        let image_keys = match msg_type {
            "image" => content["image_key"]
                .as_str()
                .map(|k| vec![k.to_string()])
                .unwrap_or_default(),
            "post" => Self::extract_post_image_keys(&content),
            _ => Vec::new(),
        };
        (text, image_keys)
    }

    /// Placeholder for attachment messages (file/audio/media). The
    /// platform-named key rides inline so the agent can fetch the body
    /// post-gate (`lark im dl <msg_id> <lark_file_key>` — the `msg_id` is
    /// in the trigger message's header; history failures get it
    /// annotated in place, see `hub::process_files_in_text`).
    pub(crate) fn attachment_placeholder(msg_type: &str, content: &serde_json::Value) -> String {
        let name = content["file_name"].as_str();
        let key = content["file_key"].as_str();
        match (name, key) {
            (Some(n), Some(k)) => format!("[{msg_type}: {n} (lark_file_key: {k})]"),
            (None, Some(k)) => format!("[{msg_type} (lark_file_key: {k})]"),
            (Some(n), None) => format!("[{msg_type}: {n}]"),
            (None, None) => format!("[{msg_type}]"),
        }
    }

    /// Expand a `merge_forward` get-message response: the API inlines the
    /// sub-messages right after the parent (`items[0]`), each a normal
    /// message the shared extractor reads; their image keys aggregate
    /// so they ride the same post-gate download as plain images. Lines
    /// mirror the hub's `[HH:MM] sender: text` quote format. A nested
    /// `merge_forward` degrades to a placeholder line — the API never
    /// inlines grandchildren.
    pub(crate) fn format_merge_forward(items: &[serde_json::Value]) -> (String, Vec<String>) {
        let mut image_keys = Vec::new();
        let mut lines = Vec::new();
        for sub in items.iter().skip(1) {
            let (text, keys) = Self::extract_history_content(sub);
            image_keys.extend(keys);
            let ts = sub["create_time"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok())
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                .unwrap_or_default();
            let sender = sub["sender"]["id"].as_str().unwrap_or("unknown");
            lines.push(format!("[{ts}] {sender}: {text}"));
        }
        let mut out = format!("[merge_forward: {} messages]", lines.len());
        if !lines.is_empty() {
            out.push('\n');
            out.push_str(&lines.join("\n"));
            out.push_str("\n[/merge_forward]");
        }
        (out, image_keys)
    }

    /// Locate the post body node: the first known locale with a content
    /// array, else the content itself (bare `{title, content}` form).
    pub(crate) fn post_node(content: &serde_json::Value) -> &serde_json::Value {
        ["zh_cn", "en_us", "ja_jp"]
            .iter()
            .map(|k| &content[*k])
            .find(|n| n["content"].is_array())
            .unwrap_or(content)
    }

    /// Extract readable text from a card (interactive) message body.
    /// Two shapes: the sent card JSON (markdown elements — schema 2.0
    /// `body.elements` or legacy v1 top-level `elements`), and the
    /// get-message API echo (legacy-rendered paragraphs of text runs —
    /// v1 cards keep their real text there). With `card_msg_content_type`
    /// the API echoes the real schema 2.0 body; without it the echo degrades
    /// to the "upgrade client" notice, which must not leak into context.
    /// The header title counts as readable text: for yomi's own status
    /// cards it is the *only* transient signal — the live body rides
    /// inside a collapsible panel (stripped here), so a running card
    /// reads as e.g. "🐾 Typing…" instead of nothing. Details panels are
    /// the exception: their body is authored content and folds back into
    /// the neutral `<details>` form (see `collect_card_markdown`).
    pub(crate) fn extract_card_text(content: &serde_json::Value) -> String {
        let title = content["header"]["title"]["content"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("");
        let with_title = |body: String| {
            if title.is_empty() {
                body
            } else if body.is_empty() {
                title.to_string()
            } else {
                format!("{title}\n{body}")
            }
        };
        let from_markdown = content["body"]["elements"]
            .as_array()
            .or_else(|| content["elements"].as_array())
            .map(|els| {
                let mut parts = Vec::new();
                collect_card_markdown(els, &mut parts);
                parts.join("\n")
            })
            .unwrap_or_default();
        if !from_markdown.is_empty() {
            return with_title(rewrite_card_at_tags(&from_markdown));
        }
        let from_runs = content["elements"]
            .as_array()
            .map(|paras| {
                paras
                    .iter()
                    .map(|para| {
                        para.as_array()
                            .map(|runs| {
                                runs.iter()
                                    .filter_map(|r| r["text"].as_str())
                                    .filter(|t| *t != UPGRADE_CLIENT_NOTICE)
                                    .collect::<String>()
                            })
                            .unwrap_or_default()
                    })
                    .filter(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        with_title(from_runs)
    }

    /// Concatenate a post message's title and paragraph text runs (posts
    /// in other locales degrade to `[post]`). `mentions` is the message's
    /// own mentions array — `at` runs carry the `@_user_N` placeholder as
    /// `user_id`, resolved here to a real `open_id`.
    ///
    /// Prefers the node's `content_v2` when present: historically the
    /// raw-markdown shape (md runs with inline `<at user_id=…>`), but
    /// current live events and API responses carry a STRUCTURED copy of
    /// the rendered runs there instead (verified 2026-10-12 — an `at`
    /// run has no `text` field, so a text-only extraction drops the
    /// mention wholesale). Both shapes are handled per run; md text
    /// keeps every inline semantic (`[t](url)`, `**`) that rendered
    /// runs drop (link hrefs degrade to bare anchor text).
    pub(crate) fn extract_post_text(
        content: &serde_json::Value,
        mentions: Option<&Vec<serde_json::Value>>,
    ) -> String {
        let node = Self::post_node(content);
        let title = node["title"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if let Some(paragraphs) = node["content_v2"].as_array() {
            let lines: Vec<String> = paragraphs
                .iter()
                .map(|para| {
                    para.as_array()
                        .map(|runs| {
                            runs.iter()
                                .map(|r| {
                                    // Structured at run (no text field):
                                    // neutral contract via mentions; md
                                    // text runs pass through for the
                                    // inline-tag rewrite below.
                                    if r["tag"].as_str() == Some("at")
                                        && r["text"].as_str().is_none()
                                    {
                                        return at_run_text(r, mentions);
                                    }
                                    r["text"].as_str().unwrap_or("").to_string()
                                })
                                .collect::<String>()
                        })
                        .unwrap_or_default()
                })
                .filter(|line| !line.is_empty())
                .collect();
            if !lines.is_empty() {
                // content_v2 原文里的 `<at user_id=…>` 标签一并落成中性
                // 契约（可读、可回环出站）。
                let body = rewrite_card_at_tags(&Self::dedup_bare_links(&lines.join("\n")));
                return match title {
                    Some(t) => format!("{t}\n{body}"),
                    None => body,
                };
            }
        }
        let mut parts = Vec::new();
        if let Some(title) = title {
            parts.push(title.to_string());
        }
        if let Some(paragraphs) = node["content"].as_array() {
            for para in paragraphs {
                let line: String = para
                    .as_array()
                    .map(|runs| {
                        runs.iter()
                            .map(|r| {
                                // at run 无 text 字段，按 id+name 落成中
                                // 性契约（否则渲染态 mention 整段丢失）。
                                if r["tag"].as_str() == Some("at") {
                                    return at_run_text(r, mentions);
                                }
                                r["text"].as_str().unwrap_or("").to_string()
                            })
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                if !line.is_empty() {
                    parts.push(line);
                }
            }
        }
        parts.join("\n")
    }

    /// Collapse markdown links whose anchor text IS the URL (`[X](X)` →
    /// `X`): auto-linked bare URLs would otherwise read twice. Real links
    /// (anchor ≠ URL) keep their `[text](url)` form.
    fn dedup_bare_links(text: &str) -> String {
        static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = RE.get_or_init(|| regex::Regex::new(r"\[([^\]\n]+)\]\(([^)\s]+)\)").unwrap());
        re.replace_all(text, |caps: &regex::Captures| {
            if caps[1] == caps[2] {
                caps[1].to_string()
            } else {
                caps[0].to_string()
            }
        })
        .into_owned()
    }

    /// Collect the `image_key`s of a post's `img` runs, in paragraph order.
    pub(crate) fn extract_post_image_keys(content: &serde_json::Value) -> Vec<String> {
        Self::post_node(content)["content"]
            .as_array()
            .map(|paras| {
                paras
                    .iter()
                    .flat_map(|p| p.as_array().into_iter().flatten())
                    .filter(|r| r["tag"].as_str() == Some("img"))
                    .filter_map(|r| r["image_key"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Extract display text from a comment reply's content elements:
    /// text runs concatenated, docs links as their URL, @-mentions as
    /// `@bot` (the bot itself) or `@user:{open_id}`.
    pub(crate) fn extract_reply_text(
        elements: Option<&Vec<serde_json::Value>>,
        bot_open_id: Option<&str>,
    ) -> String {
        let Some(elements) = elements else {
            return String::new();
        };
        elements
            .iter()
            .map(|e| match e["type"].as_str() {
                Some("text_run") => e["text_run"]["text"].as_str().unwrap_or("").to_string(),
                Some("docs_link") => e["docs_link"]["url"].as_str().unwrap_or("").to_string(),
                Some("person") => {
                    let uid = e["person"]["user_id"].as_str().unwrap_or("");
                    if !uid.is_empty() && Some(uid) == bot_open_id {
                        "@bot".to_string()
                    } else {
                        format!("@user:{uid}")
                    }
                }
                _ => String::new(),
            })
            .collect()
    }

    /// Feishu `create_time` is in milliseconds, but some v1.x events may be in
    /// seconds or microseconds. Normalise to seconds and format.
    pub(crate) fn parse_feishu_timestamp(value: &serde_json::Value) -> String {
        let ts = value
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .or_else(|| value.as_i64())
            .unwrap_or_else(|| chrono::Local::now().timestamp());

        let dt = if ts < 10_000_000_000 {
            chrono::DateTime::from_timestamp(ts, 0)
        } else if ts < 10_000_000_000_000 {
            chrono::DateTime::from_timestamp_millis(ts)
        } else {
            chrono::DateTime::from_timestamp_millis(ts / 1000)
        };
        // epoch 解析结果是 DateTime<Utc>：渲染前先转本地时区（与兜底
        // 分支、comment.rs、cron 打戳一致），否则信封头慢 8 小时且与
        // 兜底分支时区混用。
        dt.map_or_else(
            || chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            |dt| {
                dt.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            },
        )
    }

    pub(crate) fn build_card(text: &str) -> String {
        // Platform-neutral `<@USER_ID>` contract → feishu <at> syntax.
        let text =
            crate::channels::utils::rewrite_mentions(text, &|id| format!("<at id={id}></at>"));
        let mut elements = Vec::new();
        let mut details_index = 0usize;
        crate::channels::render::details::push_markdown(&mut elements, &text, &mut details_index);
        if elements.is_empty() {
            elements.push(json!({ "tag": "markdown", "content": text }));
        }
        json!({
            "schema": "2.0",
            "body": {
                "elements": elements
            }
        })
        .to_string()
    }
}

/// Rewrite Feishu's literal `@_user_N` mention placeholders into the
/// platform-neutral `<@open_id>名字` contract (name appended when the
/// payload carries one; bare `<@open_id>` otherwise). Feishu delivers
/// text messages with unreadable `@_user_1` markers plus a `mentions`
/// array mapping each key to `{id.open_id, name}` — the rewrite makes
/// mentions human-readable AND round-trippable: the neutral form is
/// exactly what the outbound path (`utils::rewrite_mentions`) turns back
/// into a real at-tag, so quoting/relaying the text preserves the target.
/// Boundary-safe `str::replace` for mention keys: `@_user_1` is a prefix
/// of `@_user_10` — a hit immediately followed by an ASCII alphanumeric
/// or `_` (key 字符集，更长的 key 必然以此延续）是假命中，原样保留并
/// 继续扫描。步进按 key 首字符的 UTF-8 长度（不假设 ASCII——服务端
/// 哪天发来多字节起首的 key 也不会切出半个字符）。
fn replace_key_bounded(text: &str, key: &str, replacement: &str) -> String {
    if key.is_empty() {
        return text.to_string();
    }
    let step = key.chars().next().map_or(1, char::len_utf8);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(key) {
        let after = &rest[pos + key.len()..];
        let false_hit = after
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if false_hit {
            out.push_str(&rest[..pos + step]); // 保留首字符，从其后继续找
            rest = &rest[pos + step..];
        } else {
            out.push_str(&rest[..pos]);
            out.push_str(replacement);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// name 是用户可控输入：角括号改写为全角（伪造中性标签注入出站的
/// 路——`<@…>` 会被 `rewrite_mentions` 当真提及），控制字符直接滤掉
/// （换行可伪造信封/引用标记行）。反引号等 markdown 字符只影响出站
/// 渲染降级，不阻断。
fn sanitize_mention_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '<' => '〈',
            '>' => '〉',
            other => other,
        })
        .collect()
}

/// A mentions entry's `open_id`: live events carry the object form
/// (`id.open_id`), the get/history APIs the string form (`id` directly)
/// — verified against the real API 2026-10-12.
fn mention_open_id(mention: &serde_json::Value) -> Option<&str> {
    mention["id"]["open_id"]
        .as_str()
        .or_else(|| mention["id"].as_str())
}

/// Render one post `at` run as the neutral contract: the run's `user_id`
/// is the `@_user_N` placeholder key on real payloads (live event AND
/// get API, 2026-10-12) — resolve it through the mentions array; a
/// direct `open_id` (older shapes) or a lookup miss stays verbatim
/// (`<@@_user_1>名字` keeps the readable name at least).
fn at_run_text(r: &serde_json::Value, mentions: Option<&Vec<serde_json::Value>>) -> String {
    let user_id = r["user_id"].as_str().unwrap_or("");
    let name = sanitize_mention_name(r["user_name"].as_str().unwrap_or(""));
    let resolved = mentions
        .into_iter()
        .flatten()
        .find(|m| m["key"].as_str() == Some(user_id))
        .and_then(mention_open_id);
    let id = resolved.unwrap_or(user_id);
    if id.is_empty() {
        return name;
    }
    format!("<@{id}>{name}")
}

/// Rewrite Feishu's literal `@_user_N` mention placeholders into the
/// platform-neutral `<@open_id>名字` contract (name appended when the
/// payload carries one; bare `<@open_id>` otherwise). Feishu delivers
/// text messages with unreadable `@_user_1` markers plus a `mentions`
/// array mapping each key to `{id.open_id, name}` — the rewrite makes
/// mentions human-readable AND round-trippable: the neutral form is
/// exactly what the outbound path (`utils::rewrite_mentions`) turns back
/// into a real at-tag, so quoting/relaying the text preserves the target.
/// Only keys listed in `mentions` are touched (a literal `@_user_1`
/// typed by hand has no array entry and stays verbatim)。**单遍替换**：
/// replacement 文本不再复扫——name 里若藏着其他 key 形态（如显示名
/// 就叫 `@_user_2`）也不会连锁替换出原文没有的提及。
pub(crate) fn rewrite_user_mention_keys(
    text: &str,
    mentions: Option<&Vec<serde_json::Value>>,
) -> String {
    let entries: Vec<(&str, String)> = mentions
        .into_iter()
        .flatten()
        .filter_map(|mention| {
            let key = mention["key"].as_str()?;
            let open_id = mention_open_id(mention)?;
            let name = sanitize_mention_name(mention["name"].as_str().unwrap_or(""));
            Some((key, format!("<@{open_id}>{name}")))
        })
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        // 所有 key 中最早出现的边界有效匹配。
        let mut best: Option<(usize, &str, &str)> = None;
        for (key, replacement) in &entries {
            let Some(pos) = rest.find(key) else { continue };
            let after = &rest[pos + key.len()..];
            let false_hit = after
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            if false_hit {
                continue;
            }
            if best.as_ref().is_none_or(|(bp, _, _)| pos < *bp) {
                best = Some((pos, key, replacement));
            }
        }
        let Some((pos, key, replacement)) = best else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        out.push_str(replacement);
        rest = &rest[pos + key.len()..];
    }
    out
}

pub(crate) fn strip_bot_mention(
    text: &str,
    mentions: Option<&Vec<serde_json::Value>>,
    bot_open_id: Option<&str>,
) -> String {
    let Some(bot_open_id) = bot_open_id else {
        return text.trim().to_string();
    };
    mentions
        .into_iter()
        .flatten()
        .filter(|mention| mention["id"]["open_id"].as_str() == Some(bot_open_id))
        .filter_map(|mention| mention["key"].as_str())
        .fold(text.to_string(), |text, key| {
            replace_key_bounded(&text, key, "")
        })
        .trim()
        .to_string()
}

/// Collect readable markdown from card elements in order: a `markdown`
/// element contributes its content verbatim; a details panel (`element_id`
/// `yomi_details_*`) folds back into the neutral `<details>` form so a
/// quoted or relayed card keeps its fold (and its body — the block is
/// authored content, not process noise). Every other collapsible panel is
/// the run trace and stays stripped: that narrative is human-only.
fn collect_card_markdown(elements: &[serde_json::Value], out: &mut Vec<String>) {
    for element in elements {
        match element["tag"].as_str() {
            Some("markdown") => {
                if let Some(content) = element["content"].as_str() {
                    out.push(content.to_string());
                }
            }
            Some("collapsible_panel") => {
                let is_details = element["element_id"].as_str().is_some_and(|id| {
                    id.starts_with(crate::channels::render::details::ELEMENT_ID_PREFIX)
                });
                if !is_details {
                    continue;
                }
                let title = element["header"]["title"]["content"]
                    .as_str()
                    .map_or("", str::trim);
                let mut body = Vec::new();
                collect_card_markdown(
                    element["elements"].as_array().map_or(&[], Vec::as_slice),
                    &mut body,
                );
                if body.is_empty() {
                    continue;
                }
                let mut block = String::from("<details>");
                if !title.is_empty() {
                    let _ = write!(block, "\n<summary>{title}</summary>");
                }
                block.push('\n');
                block.push_str(&body.join("\n"));
                block.push_str("\n</details>");
                out.push(block);
            }
            _ => {}
        }
    }
}

/// Rewrite a card's native `<at id=ou_x>name</at>` mention tags into the
/// platform-neutral `<@ou_x>name` contract (see the agent prompt's Mentions
/// section). The get-message API normalizes the tag to `id=` and drops the
/// display name, so `<at id=ou_x></at>` degrades to bare `<@ou_x>`. Fenced
/// code blocks and inline code spans are left untouched (shared walker) so
/// an example shown literally stays literal. The id attribute tolerates
/// optional quotes.
pub(crate) fn rewrite_card_at_tags(text: &str) -> String {
    crate::channels::utils::map_outside_code_spans(text, &mut |segment, out| {
        rewrite_at_tag_segment(segment, out);
    })
}

pub(crate) fn rewrite_at_tag_segment(segment: &str, out: &mut String) {
    use std::fmt::Write as _;
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // `<at id=ou_x>name</at>` / `<at user_id=ou_x>name</at>`（post 的
    // content_v2 原文形态），id 可带引号——id 边界同中性契约
    // (`{1,64}`)；name 为任意非 `<` 文本。
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r#"<at\s+(?:user_)?id=(?:"([A-Za-z0-9_\-]{1,64})"|([A-Za-z0-9_\-]{1,64}))>([^<]*)</at>"#,
        )
        .unwrap()
    });
    let mut last = 0;
    for cap in re.captures_iter(segment) {
        let m = cap.get(0).unwrap();
        out.push_str(&segment[last..m.start()]);
        let id = cap.get(1).or_else(|| cap.get(2)).map_or("", |g| g.as_str());
        let name = cap.get(3).map_or("", |g| g.as_str());
        let _ = write!(out, "<@{id}>{name}");
        last = m.end();
    }
    out.push_str(&segment[last..]);
}

#[cfg(test)]
#[path = "feishu_text_test.rs"]
mod tests;
