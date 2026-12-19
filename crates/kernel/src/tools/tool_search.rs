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

/// Fixed description (never lists tools or namespaces, so it never drifts).
pub const TOOL_SEARCH_DESCRIPTION: &str = "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`.";

/// Assembled per-session tool registry, exposure policy and static namespace index.
pub struct SessionToolSet {
    pub registry: ToolRegistry,
    pub policy: ToolExposurePolicy,
    pub sources: Vec<Arc<dyn ToolCatalog>>,
    pub namespaces: Vec<ToolNamespace>,
}

/// Single assembly path shared by `Agent` and `btw` so their `tool_search`
/// presence, add-only dynamic tools and exposure policy cannot drift.
pub fn build_session_tools(
    mut registry: ToolRegistry,
    tool_blocklist: &[String],
    defer_tools: &[String],
    enable_tool_search_cfg: bool,
    extra_sources: Vec<Arc<dyn ToolCatalog>>,
) -> SessionToolSet {
    for source in &extra_sources {
        registry.sync_catalog_add_only(source.catalog_tools(), tool_blocklist);
    }

    let policy = ToolExposurePolicy::new(tool_blocklist.to_vec(), defer_tools.to_vec());
    let defer_active = enable_tool_search_cfg
        || !defer_tools.is_empty()
        || extra_sources.iter().any(|s| s.has_deferred_tools());
    if defer_active && super::passes_blocklist(TOOL_SEARCH_TOOL_NAME, tool_blocklist) {
        let static_candidates = registry.tool_snapshot();
        registry.register(ToolSearchTool::new(
            policy.clone(),
            static_candidates,
            extra_sources.clone(),
        ));
    }

    let mut ns_map: BTreeMap<String, ToolNamespace> = BTreeMap::new();
    for source in &extra_sources {
        for ns in source.static_namespaces() {
            ns_map.entry(ns.name.clone()).or_insert(ns);
        }
    }
    let namespaces = ns_map.into_values().collect();

    SessionToolSet {
        registry,
        policy,
        sources: extra_sources,
        namespaces,
    }
}

/// Fold `declared` names for gating an in-flight tool batch. Excludes the
/// trailing pending assistant message's own `tool_calls` from `called` so a
/// deferred tool called in that batch cannot justify its own execution.
pub fn gate_declared_names(
    policy: &ToolExposurePolicy,
    registry: &ToolRegistry,
    messages: &[Arc<crate::types::Message>],
) -> BTreeSet<String> {
    use crate::types::Role;
    let mut end = messages.len();
    for (i, m) in messages.iter().enumerate().rev() {
        if m.role == Role::User {
            break;
        }
        if m.role == Role::Assistant
            && m.tool_calls.as_ref().is_some_and(|tc| !tc.is_empty())
            && !messages[i + 1..].iter().any(|n| n.role == Role::User)
        {
            end = i;
            break;
        }
    }
    let unlocked = super::exposure::unlocked_tool_names(messages[..end].iter().map(|m| m.as_ref()));
    let called = super::exposure::called_tool_names(messages[..end].iter().map(|m| m.as_ref()));
    policy
        .declared_definitions(registry, &unlocked, &called)
        .into_iter()
        .map(|d| d.name.clone())
        .collect()
}

pub struct ToolSearchTool {
    policy: ToolExposurePolicy,
    static_candidates: Vec<Arc<dyn Tool>>,
    sources: Vec<Arc<dyn ToolCatalog>>,
}

impl ToolSearchTool {
    pub fn new(
        policy: ToolExposurePolicy,
        static_candidates: Vec<Arc<dyn Tool>>,
        sources: Vec<Arc<dyn ToolCatalog>>,
    ) -> Self {
        Self {
            policy,
            static_candidates,
            sources,
        }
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
                    "description": format!("Maximum number of tools to return. Defaults to {DEFAULT_TOOL_SEARCH_LIMIT}.")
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

    async fn exec(&self, args: Value, _ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        if query.trim().is_empty() {
            return Ok(ToolOutput::error("query must not be empty"));
        }
        let limit = match args.get("limit").filter(|v| !v.is_null()) {
            None => DEFAULT_TOOL_SEARCH_LIMIT,
            Some(v) => match v.as_u64().filter(|&n| n > 0) {
                Some(n) => usize::try_from(n).unwrap_or(DEFAULT_TOOL_SEARCH_LIMIT),
                None => return Ok(ToolOutput::error("limit must be a positive integer")),
            },
        };

        // Static registry tools win name collisions, matching ToolRegistry.
        let mut pool: BTreeMap<String, Arc<dyn Tool>> = BTreeMap::new();
        for tool in &self.static_candidates {
            pool.entry(tool.name().to_string())
                .or_insert_with(|| Arc::clone(tool));
        }
        for source in &self.sources {
            for tool in source.catalog_tools() {
                pool.entry(tool.name().to_string()).or_insert(tool);
            }
        }

        let mut candidates: Vec<Arc<dyn Tool>> = Vec::new();
        let mut documents = Vec::new();
        for tool in pool.into_values() {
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
            documents.push(SearchDocument {
                name: tool.name().to_string(),
                text: tool_search_text(tool.desc(), &schema),
                namespace_text,
            });
            candidates.push(tool);
        }

        let matched_names = rank_documents(query, &documents, limit);
        if matched_names.is_empty() {
            return Ok(ToolOutput::text("No matching tools found."));
        }

        let by_name: BTreeMap<&str, &Arc<dyn Tool>> =
            candidates.iter().map(|t| (t.name(), t)).collect();
        let mut names: Vec<String> = Vec::with_capacity(matched_names.len());
        let mut lines = Vec::with_capacity(matched_names.len());
        for name in matched_names {
            if let Some(tool) = by_name.get(name.as_str()) {
                let first_line = tool.desc().trim().lines().next().unwrap_or("").trim();
                lines.push(format!("- {name}: {first_line}"));
                names.push(name);
            }
        }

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
        Ok(out)
    }
}

#[cfg(test)]
#[path = "tool_search_test.rs"]
mod tests;
