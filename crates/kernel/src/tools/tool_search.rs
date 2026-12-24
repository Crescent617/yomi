//! Built-in `tool_search` tool: BM25 search over deferred tools and activation
//! via `_meta` on the persisted tool result message (next-turn effect).

use super::exposure::{encode_tool_additions, is_input_schema_declarable, ToolExposurePolicy};
use super::search_rank::{rank_documents, tool_search_text, SearchDocument};
use super::{Tool, ToolCatalog, ToolExecCtx, ToolExposure, ToolNamespace, ToolRegistry};
use crate::permission::Level;
use crate::types::{Result, ToolOutput, TOOL_ADDITIONS_META_KEY};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const TOOL_SEARCH_TOOL_NAME: &str = "tool_search";
pub const DEFAULT_TOOL_SEARCH_LIMIT: usize = 8;
const MAX_TOOL_SEARCH_LIMIT: usize = 50;
const FIRST_LINE_MAX_CHARS: usize = 160;

/// Fixed description (never lists tools or namespaces, so it never drifts).
pub const TOOL_SEARCH_DESCRIPTION: &str = "Search deferred tools by keyword and load matching ones for the next model request. Loaded tools cannot be called in the same batch. Tools already declared upfront do not need searching. Nested script calls: matches are called directly by name; activation does not apply.";

/// Assembled per-session tool registry, exposure policy and static namespace index.
pub struct SessionToolSet {
    pub registry: ToolRegistry,
    pub policy: ToolExposurePolicy,
    pub namespaces: Vec<ToolNamespace>,
    pub defer_active: bool,
}

/// Pure session defer plan shared by `build_session_tools` and prompt preview.
pub struct SessionDeferPlan {
    pub defer_active: bool,
    pub register_tool_search: bool,
    pub namespaces: Vec<ToolNamespace>,
}

pub fn plan_session_defer(
    tool_blocklist: &[String],
    defer_tools: &[String],
    sources: &[Arc<dyn ToolCatalog>],
) -> SessionDeferPlan {
    let defer_active = !defer_tools.is_empty() || sources.iter().any(|s| s.has_deferred_tools());
    let policy = ToolExposurePolicy::new(tool_blocklist.to_vec(), defer_tools.to_vec());
    let register_tool_search = defer_active && !policy.is_blocked(TOOL_SEARCH_TOOL_NAME);
    let namespaces = if register_tool_search {
        let mut ns_map: BTreeMap<String, ToolNamespace> = BTreeMap::new();
        for source in sources {
            for ns in source.static_namespaces() {
                ns_map.entry(ns.name.clone()).or_insert(ns);
            }
        }
        ns_map.into_values().collect()
    } else {
        Vec::new()
    };
    SessionDeferPlan {
        defer_active,
        register_tool_search,
        namespaces,
    }
}

/// Per-batch context passed to `tool_search` so it searches the live execution
/// registry and already-unlocked set.
#[derive(Clone)]
pub struct ToolSearchContext {
    pub registry: ToolRegistry,
    pub unlocked: BTreeSet<String>,
}

/// Single assembly path shared by `Agent` and `btw` so their `tool_search`
/// presence, add-only dynamic tools and exposure policy cannot drift.
pub fn build_session_tools(
    mut registry: ToolRegistry,
    tool_blocklist: &[String],
    defer_tools: &[String],
    extra_sources: Vec<Arc<dyn ToolCatalog>>,
) -> SessionToolSet {
    let policy = ToolExposurePolicy::new(tool_blocklist.to_vec(), defer_tools.to_vec());
    for source in &extra_sources {
        registry.sync_catalog_add_only(source.catalog_tools(), |name| policy.is_blocked(name));
    }

    let plan = plan_session_defer(tool_blocklist, defer_tools, &extra_sources);
    let ts_allowed = !policy.is_blocked(TOOL_SEARCH_TOOL_NAME);
    if plan.register_tool_search {
        registry.register(ToolSearchTool::new(policy.clone()));
    } else if plan.defer_active && !ts_allowed {
        tracing::warn!(
            "tool_search is blocked by tool_blocklist; deferred tools cannot be activated via tool_search"
        );
    }

    SessionToolSet {
        registry,
        policy,
        namespaces: plan.namespaces,
        defer_active: plan.defer_active,
    }
}

/// Declared names for test assertions from persisted `_meta` unlocks only.
#[cfg(test)]
pub fn gate_declared_names(
    policy: &ToolExposurePolicy,
    registry: &ToolRegistry,
    messages: &[Arc<crate::types::Message>],
) -> BTreeSet<String> {
    policy.declared_names_for_messages(registry, messages)
}

pub struct ToolSearchTool {
    policy: ToolExposurePolicy,
}

impl ToolSearchTool {
    pub fn new(policy: ToolExposurePolicy) -> Self {
        Self { policy }
    }

    fn summary_line(tool: &dyn Tool) -> String {
        tool.desc()
            .trim()
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(FIRST_LINE_MAX_CHARS)
            .collect()
    }

    fn summary_lines(registry: &ToolRegistry, names: &[String]) -> Vec<String> {
        names
            .iter()
            .filter_map(|name| {
                registry
                    .get(name)
                    .map(|tool| format!("- {name}: {}", Self::summary_line(tool.as_ref())))
            })
            .collect()
    }

    fn already_loaded_output(
        registry: &ToolRegistry,
        names: &[String],
        limit: usize,
    ) -> ToolOutput {
        let lines = Self::summary_lines(registry, &names[..names.len().min(limit)]);
        ToolOutput::text(format!(
            "Matching tools are already loaded and available to call directly:\n{}",
            lines.join("\n")
        ))
    }

    fn is_exact_name_match(name: &str, query: &str) -> bool {
        let q = query.trim();
        !q.is_empty()
            && (name.eq_ignore_ascii_case(q)
                || name
                    .rsplit_once("__")
                    .is_some_and(|(_, seg)| seg.eq_ignore_ascii_case(q)))
    }
}

#[async_trait::async_trait]
impl Tool for ToolSearchTool {
    fn name(&self) -> &str {
        TOOL_SEARCH_TOOL_NAME
    }

    fn desc(&self) -> &str {
        TOOL_SEARCH_DESCRIPTION
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query for deferred tools."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_TOOL_SEARCH_LIMIT,
                    "description": format!("Maximum number of tools to return. Defaults to {DEFAULT_TOOL_SEARCH_LIMIT}, capped at {MAX_TOOL_SEARCH_LIMIT}.")
                }
            },
            "required": ["query"]
        })
    }

    fn level(&self) -> Option<Level> {
        Some(Level::Safe)
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        if query.trim().is_empty() {
            return Ok(ToolOutput::error("query must not be empty"));
        }
        let limit = match args.get("limit").filter(|v| !v.is_null()) {
            None => DEFAULT_TOOL_SEARCH_LIMIT,
            Some(v) => match v.as_u64().filter(|&n| n > 0) {
                Some(n) => usize::try_from(n)
                    .unwrap_or(usize::MAX)
                    .min(MAX_TOOL_SEARCH_LIMIT),
                None => return Ok(ToolOutput::error("limit must be a positive integer")),
            },
        };

        let Some(ts_ctx) = ctx.tool_search_context.as_ref() else {
            return Ok(ToolOutput::error("tool_search execution context missing"));
        };

        let mut all_docs = Vec::new();
        for tool in ts_ctx.registry.tool_snapshot() {
            if self.policy.exposure_of(tool.as_ref()) != ToolExposure::Deferred
                || self.policy.is_blocked(tool.name())
            {
                continue;
            }
            let schema = tool.schema();
            if !is_input_schema_declarable(&schema) {
                continue;
            }
            let namespace_text = tool
                .namespace()
                .map(|ns| format!("{} {}", ns.name, ns.description.unwrap_or_default()));
            all_docs.push(SearchDocument {
                name: tool.name().to_string(),
                text: tool_search_text(tool.desc(), &schema),
                namespace_text,
            });
        }
        if all_docs.is_empty() {
            return Ok(ToolOutput::text("No matching tools found."));
        }

        let ranked = rank_documents(query, &all_docs, all_docs.len());
        // Script path (nested `yomi tool call`): every nested call gets a fresh
        // context with an empty unlocked set, and the script registry already
        // contains every deferred tool — "activation" never takes effect here.
        // Return the ranked matches with honest wording and no _meta hint.
        if ctx.for_script {
            let names: Vec<String> = ranked.into_iter().take(limit).collect();
            if names.is_empty() {
                return Ok(ToolOutput::text("No matching tools found."));
            }
            let lines = Self::summary_lines(&ts_ctx.registry, &names);
            return Ok(ToolOutput::text(format!(
                "Top {} match{} (call any of these directly by name in your script — no activation needed):\n{}",
                names.len(),
                if names.len() == 1 { "" } else { "es" },
                lines.join("\n")
            )));
        }

        let (loaded, unloaded): (Vec<String>, Vec<String>) = ranked
            .into_iter()
            .partition(|name| ts_ctx.unlocked.contains(name));

        let exact_loaded: Vec<String> = loaded
            .iter()
            .filter(|name| Self::is_exact_name_match(name, query))
            .cloned()
            .collect();
        if !exact_loaded.is_empty()
            && !unloaded
                .first()
                .is_some_and(|name| Self::is_exact_name_match(name, query))
        {
            return Ok(Self::already_loaded_output(
                &ts_ctx.registry,
                &exact_loaded,
                limit,
            ));
        }

        if !unloaded.is_empty() {
            let names: Vec<String> = unloaded.into_iter().take(limit).collect();
            let lines = Self::summary_lines(&ts_ctx.registry, &names);
            let plural = if names.len() == 1 { "" } else { "s" };
            let text = format!(
                "Loaded {} tool{}. They are available from your next call:\n{}",
                names.len(),
                plural,
                lines.join("\n")
            );
            let mut out = ToolOutput::text(text);
            if let Some(encoded) = encode_tool_additions(&names) {
                out = out.with_meta(TOOL_ADDITIONS_META_KEY, encoded);
            }
            return Ok(out);
        }

        if !loaded.is_empty() {
            return Ok(Self::already_loaded_output(
                &ts_ctx.registry,
                &loaded,
                limit,
            ));
        }

        Ok(ToolOutput::text("No matching tools found."))
    }
}

#[cfg(test)]
#[path = "tool_search_test.rs"]
mod tests;
