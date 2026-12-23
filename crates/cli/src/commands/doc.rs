//! `yomi doc` —— 内置手册：话题索引、整篇输出、按节输出。
//!
//! 内容以 markdown 文件存于 `crates/cli/docs/`，`include_str!` 编译进
//! 二进制：文档版本与代码严格一致，无网络、无漂移源。索引页的一行简介
//! 兼作触发词载体——任务词面对不上 system prompt 那行话题名单时，
//! agent 靠这一页找回召回率，简介要当 description 写。

use anyhow::{bail, Result};
use std::fmt::Write as _;

struct Topic {
    name: &'static str,
    /// 旧名或常用叫法：仍是有效入口，索引里只列正式名。
    aliases: &'static [&'static str],
    summary: &'static str,
    content: &'static str,
}

const TOPICS: &[Topic] = &[
    Topic {
        name: "skills",
        aliases: &["skill"],
        summary: "skill 体系：三层目录与优先级、SKILL.md 格式、安装/调试 skill",
        content: include_str!("../../docs/skills.md"),
    },
    Topic {
        name: "config",
        aliases: &[],
        summary: "配置：config show/get/set/schema、daemon reload 热更边界、[env] 注入、socket 鉴权",
        content: include_str!("../../docs/config.md"),
    },
    Topic {
        name: "mcp",
        aliases: &["mcp-server"],
        summary: "插件 MCP（stdio/HTTP，默认 defer）与 tool_search：包内 mcp.toml、exposure、权限、超时、mcp 命令、tool_support",
        content: include_str!("../../docs/mcp.md"),
    },
    Topic {
        name: "code-mode",
        aliases: &["codemode", "python", "orchestration"],
        summary: "程序式工具编排：shell interpreter=python、零 import tools.*、yomi tool call 信封与 exit code、tools.map",
        content: include_str!("../../docs/code-mode.md"),
    },
    Topic {
        name: "channels",
        aliases: &["channel"],
        summary: "通道：connect 扫码接入、平台能力对照、门禁与白名单、生效方式、微信 24 小时窗口",
        content: include_str!("../../docs/channels.md"),
    },
    Topic {
        name: "sessions",
        aliases: &["session"],
        summary: "会话：检索回读（list/search/cat）、子代理追踪、驱动（btw/send/wait/cancel/ctx/mailbox）、运行态、规则文件与 route_session",
        content: include_str!("../../docs/sessions.md"),
    },
    Topic {
        name: "cron",
        aliases: &[],
        summary: "定时任务（cron job）：create/update/trigger、一次性触发、precheck 门、退出码 42",
        content: include_str!("../../docs/cron.md"),
    },
    Topic {
        name: "tasks",
        aliases: &["task"],
        summary: "任务账本与验收：create/comment、status(open/blocked/review/done/cancelled)、assign、owner 与 creator 分工、投递与轮次、权限",
        content: include_str!("../../docs/tasks.md"),
    },
    Topic {
        name: "daemon",
        aliases: &[],
        summary: "daemon：status/restart/stop/config、reload 热更、自杀式重启",
        content: include_str!("../../docs/daemon.md"),
    },
    Topic {
        name: "extensions",
        // `extension`（单数）也落在这里：问「怎么扩展 yomi」的人要的先是总览，
        // 由总览那张表再指到具体的包契约。
        aliases: &["extension"],
        summary: "扩展 yomi 的方式总览：hook / 外挂 tool / 飞书卡片触发器 / 扩展包",
        content: include_str!("../../docs/extensions.md"),
    },
    Topic {
        name: "ext-pkg",
        aliases: &[],
        summary: "扩展包契约：ext.toml 格式、install/list/remove 幂等语义、snippet 拼装、bin/PATH",
        content: include_str!("../../docs/ext-pkg.md"),
    },
    Topic {
        name: "hooks",
        aliases: &["hook"],
        summary: "hook 契约：pre_tool_use 否决闸、turn/daemon 生命周期通知、stdin schema、退出码",
        content: include_str!("../../docs/hooks.md"),
    },
    Topic {
        name: "tools",
        aliases: &["tool"],
        summary: "外挂 tool 契约：tool.json manifest、调用协议、图片回传、审批级别",
        content: include_str!("../../docs/tools.md"),
    },
    Topic {
        name: "card-triggers",
        aliases: &[],
        summary: "飞书卡片触发器契约：ext_ 路由、stdin schema、改卡路径",
        content: include_str!("../../docs/card-triggers.md"),
    },
    Topic {
        name: "wire",
        aliases: &["protocol"],
        summary: "WS/IPC wire 协议：连接鉴权、帧格式与 hello 握手、rpc 方法发现、通道事件订阅与 resolve_channel_session",
        content: include_str!("../../docs/wire.md"),
    },
    Topic {
        name: "debug",
        aliases: &[],
        summary: "调试：headless 运行与退出码、events 流、rpc 逃生舱口、usage 用量、gc 清理、日志",
        content: include_str!("../../docs/debug.md"),
    },
    Topic {
        name: "websearch",
        aliases: &[],
        summary: "web_search 工具：引擎 fallback 顺序、env 配置、SearXNG 的 json 格式坑",
        content: include_str!("../../docs/websearch.md"),
    },
    Topic {
        name: "deployment",
        aliases: &[],
        summary: "部署：容器/K8s readiness 探针",
        content: include_str!("../../docs/deployment.md"),
    },
];

/// 按名字或别名找主题。
fn lookup(name: &str) -> Option<&'static Topic> {
    let name = name.trim();
    TOPICS
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(name))
        .or_else(|| {
            TOPICS
                .iter()
                .find(|t| t.aliases.iter().any(|a| a.eq_ignore_ascii_case(name)))
        })
}

fn render_index() -> String {
    let mut out = String::from(
        "yomi 内置手册。看整篇：yomi doc <topic>；只看一节：yomi doc <topic> <节名>\n\n",
    );
    let width = TOPICS.iter().map(|t| t.name.len()).max().unwrap_or(0);
    for t in TOPICS {
        let _ = writeln!(out, "{:<width$}  {}", t.name, t.summary, width = width);
    }
    out
}

/// 一行标题 + 它在原文里的行号（0 起）。
struct Heading {
    level: usize,
    text: String,
    line: usize,
}

/// 扫描标题行。围栏代码块里的 `# 注释` 不算标题——hook/tool 文档里全是
/// shell 片段，不跳过就会把代码注释切成「节」。
fn headings(content: &str) -> Vec<Heading> {
    let mut out = Vec::new();
    let mut fence: Option<&'static str> = None;
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        let level = trimmed.chars().take_while(|c| *c == '#').count();
        if (2..=3).contains(&level) && trimmed.chars().nth(level) == Some(' ') {
            out.push(Heading {
                level,
                text: trimmed[level..].trim().to_string(),
                line: idx,
            });
        }
    }
    out
}

/// 该主题下可检索的节名（「没匹配上」时提示用）。
fn section_names(topic: &Topic) -> Vec<String> {
    headings(topic.content)
        .into_iter()
        .filter(|h| h.level == 2)
        .map(|h| h.text)
        .collect()
}

/// 取匹配到的那一节：从标题行到下一个同级或更高级标题之前。三级标题
/// 前面补一行所属二级标题作定位——只补那一行，不把父节里前面的兄弟节
/// 一起带出来（否则问一个三级小节会连带半篇）。
fn section_excerpt(topic: &Topic, matched: &Heading, all: &[Heading]) -> String {
    let lines: Vec<&str> = topic.content.lines().collect();
    let end = all
        .iter()
        .find(|h| h.line > matched.line && h.level <= matched.level)
        .map_or(lines.len(), |h| h.line);
    let body = lines[matched.line..end].join("\n").trim_end().to_string();
    match all
        .iter()
        .rev()
        .find(|h| h.level == 2 && h.line < matched.line)
        .filter(|_| matched.level > 2)
    {
        Some(parent) => format!("{}\n\n{body}\n", lines[parent.line].trim_end()),
        None => body + "\n",
    }
}

/// 按节名检索（标题子串匹配，大小写不敏感）。没命中返回空。
fn render_section(topic: &Topic, needle: &str) -> Vec<String> {
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let all = headings(topic.content);
    let title = topic
        .content
        .lines()
        .find(|l| l.starts_with("# "))
        .map_or(topic.name, |l| l.trim_start_matches("# ").trim());
    all.iter()
        .filter(|h| h.text.to_lowercase().contains(&needle))
        .map(|h| {
            format!(
                "# {title} › {}\n\n{}",
                h.text,
                section_excerpt(topic, h, &all)
            )
        })
        .collect()
}

pub fn run(topic: Option<&str>, section: Option<&str>) -> Result<()> {
    let Some(name) = topic else {
        print!("{}", render_index());
        return Ok(());
    };
    let Some(topic) = lookup(name) else {
        let valid = TOPICS.iter().map(|t| t.name).collect::<Vec<_>>().join(", ");
        bail!("unknown doc topic '{name}'. Topics: {valid}");
    };
    // 空串按「没传」处理：脚本里 `yomi doc "$t" "$s"` 传空变量不该报错。
    let Some(needle) = section.filter(|s| !s.trim().is_empty()) else {
        print!("{}", topic.content);
        return Ok(());
    };
    let hits = render_section(topic, needle);
    if hits.is_empty() {
        let sections = section_names(topic);
        if sections.is_empty() {
            // 短主题不分节（cron、daemon 等），整篇读即可，别让人以为是自己打错了。
            bail!(
                "topic '{}' has no sections to search; read the whole page: yomi doc {}",
                topic.name,
                topic.name
            );
        }
        bail!(
            "topic '{}' has no section matching '{needle}'. Sections: {}",
            topic.name,
            sections.join(" / ")
        );
    }
    print!("{}", hits.join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_topic_has_non_empty_markdown_with_heading() {
        for t in TOPICS {
            assert!(!t.content.trim().is_empty(), "topic {} is empty", t.name);
            assert!(
                t.content.trim_start().starts_with("# "),
                "topic {} must start with a markdown heading",
                t.name
            );
            assert!(!t.summary.is_empty(), "topic {} missing summary", t.name);
        }
    }

    #[test]
    fn sessions_doc_stays_under_16000_bytes() {
        let c = lookup("sessions").unwrap().content;
        assert!(
            c.len() < 16_000,
            "sessions doc must stay under 16000B compact budget: {}B",
            c.len()
        );
    }

    #[test]
    fn topic_names_and_aliases_are_unique() {
        let mut names: Vec<&str> = TOPICS
            .iter()
            .flat_map(|t| std::iter::once(t.name).chain(t.aliases.iter().copied()))
            .collect();
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(names.len(), total, "topic 名或别名重复了");
    }

    #[test]
    fn one_word_extension_lands_on_the_overview() {
        // 单数与复数落到同一篇（总览），再由总览那张表指到 `ext-pkg`。
        // 两个几乎一样的名字各指一篇，正是当初读错的原因。
        assert_eq!(lookup("extension").unwrap().name, "extensions");
        assert_eq!(
            lookup("extension").unwrap().name,
            lookup("extensions").unwrap().name
        );
        assert_eq!(lookup("EXT-PKG").unwrap().name, "ext-pkg");
        for singular in ["skill", "channel", "session", "task", "hook", "tool"] {
            assert_eq!(
                lookup(singular).unwrap().name,
                format!("{singular}s"),
                "单数别名 {singular} 应落到复数主题"
            );
        }
        assert!(lookup("nope").is_none());
    }

    #[test]
    fn index_lists_every_topic() {
        let index = render_index();
        for t in TOPICS {
            assert!(index.contains(t.name), "index missing {}", t.name);
            assert!(
                index.contains(t.summary),
                "index missing summary of {}",
                t.name
            );
        }
        // 节级读取要能被发现，否则没人会用它。
        assert!(index.contains("yomi doc <topic> <节名>"));
    }

    #[test]
    fn code_fences_are_not_mistaken_for_headings() {
        // hooks/tools 文档里全是 shell 片段，`# 注释` 不能被当成节。
        let topic = lookup("hooks").unwrap();
        let names = section_names(topic);
        assert!(names.iter().any(|n| n == "退出码"), "{names:?}");
        assert!(
            !names.iter().any(|n| n.contains("只拦 shell")),
            "代码块里的注释被当成了节：{names:?}"
        );
    }

    #[test]
    fn a_section_excerpt_stops_at_the_next_peer_heading() {
        let hits = render_section(lookup("hooks").unwrap(), "退出码");
        assert_eq!(hits.len(), 1, "退出码 应当只命中一节");
        let hit = &hits[0];
        assert!(hit.starts_with("# hook 契约 › 退出码"), "{hit:.80}");
        // 命中节的内容在，下一节的内容不在。
        assert!(!hit.contains("与 Claude Code 的已知差异"), "越界到下一节");
    }

    #[test]
    fn a_third_level_section_brings_its_parent_heading() {
        let hits = render_section(lookup("ext-pkg").unwrap(), "ext.toml");
        assert_eq!(hits.len(), 1, "{}", hits.len());
        // 三级标题的片段要带上所属二级标题，否则看不出这节属于哪块。
        assert!(hits[0].contains("## 包格式"), "{}", hits[0]);
        assert!(hits[0].contains("### ext.toml"), "{}", hits[0]);
    }

    #[test]
    fn a_third_level_section_does_not_drag_in_earlier_siblings() {
        // ext-pkg 的 `## 包格式` 下有 `### ext.toml` 与 `### init 安装钩子`：
        // 问 init 只该拿到它自己（加上父标题一行），不该带出 ext.toml 的正文。
        let hits = render_section(lookup("ext-pkg").unwrap(), "init 安装钩子");
        assert_eq!(hits.len(), 1, "{}", hits.len());
        let hit = &hits[0];
        assert!(hit.contains("## 包格式"), "缺父标题定位：{hit:.80}");
        assert!(hit.contains("### init 安装钩子"), "{hit:.80}");
        assert!(!hit.contains("### ext.toml"), "把前面的兄弟节带出来了");
    }

    #[test]
    fn a_topic_without_sections_says_to_read_the_whole_page() {
        // cron 只有 11 行、不分节：让人去整篇读，别显得像打错了节名。
        let err = run(Some("cron"), Some("任意")).unwrap_err();
        assert!(err.to_string().contains("read the whole page"), "{err}");
    }

    #[test]
    fn a_blank_section_means_the_whole_page() {
        // 脚本里 `yomi doc "$t" "$s"` 传了空变量不该报错。
        assert!(run(Some("hooks"), Some("   ")).is_ok());
        assert!(run(Some("hooks"), Some("")).is_ok());
    }

    #[test]
    fn an_unknown_section_lists_the_available_ones() {
        let err = run(Some("hooks"), Some("不存在的一节")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("退出码"), "应列出可选节：{msg}");
    }

    #[test]
    fn every_cross_reference_points_at_a_real_topic() {
        // 文档里写了 `yomi doc <名>` 就得真能读到——改名或删主题时这条会红。
        for t in TOPICS {
            let mut rest = t.content;
            while let Some(pos) = rest.find("yomi doc ") {
                let after = &rest[pos + "yomi doc ".len()..];
                let name: String = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .collect();
                if !name.is_empty() {
                    assert!(
                        lookup(&name).is_some(),
                        "topic {} 指向了不存在的主题 '{name}'",
                        t.name
                    );
                }
                rest = after;
            }
        }
    }

    #[test]
    fn task_prompt_section_pointers_resolve_uniquely() {
        // 信封与 owner 通知尾段引导模型按节查询这两条命令：改节名或加同名
        // 子标题会让引导失效或一次吐出多节，这里锁死唯一命中与移交内容。
        let topic = lookup("tasks").expect("tasks topic");
        let exec = render_section(topic, "执行方");
        assert_eq!(exec.len(), 1, "执行方节须唯一命中: {}", exec.len());
        for needle in [
            "--reason",
            "dependency",
            "environment",
            "yomi task status review",
        ] {
            assert!(exec[0].contains(needle), "执行方节缺 {needle}");
        }
        let owner = render_section(topic, "owner");
        assert_eq!(owner.len(), 1, "owner 节须唯一命中: {}", owner.len());
        for needle in [
            "post_message",
            "agent_id",
            "yomi task status done",
            "纯文本回复",
        ] {
            assert!(owner[0].contains(needle), "owner 节缺 {needle}");
        }
    }

    #[tokio::test]
    async fn the_system_prompt_only_names_real_topics() {
        // 系统提示那行话题名单是硬编码的（内核不认识这张表），它只需覆盖几个
        // 常用领域，真正的入口是 `yomi doc` 索引页。会出问题的是反向漂移：
        // 名单里留着已经改名或删掉的主题，提示里说有、实际读不到。
        let prompt = kernel::SystemPromptBuilder::new()
            .base_prompt("base")
            .build()
            .await;
        let listed = prompt
            .lines()
            .find(|line| line.contains("yomi doc [topic]"))
            .and_then(|line| line.split(" — about ").nth(1))
            .and_then(|rest| rest.split(')').next())
            .expect("system prompt 里应有一行手册指针");
        let mut seen = 0;
        for name in listed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            assert!(
                lookup(name).is_some(),
                "系统提示点名了不存在的主题 '{name}'"
            );
            seen += 1;
        }
        assert!(seen >= 5, "系统提示的话题名单看着不像名单：{listed}");
    }
}
