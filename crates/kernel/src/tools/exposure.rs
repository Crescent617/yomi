//! Deferred tool exposure policy and `_meta` transcript fold helpers.
//!
//! Source of truth: `TOOL_ADDITIONS_META_KEY` on persisted `Message`s. Both
//! `declared` computation and provider wire projection derive from it, so
//! compaction, rewind and resume stay consistent without extra state.

use super::{passes_blocklist, tool_definition, Tool, ToolExposure, ToolRegistry};
use crate::types::{Message, ToolDefinition, TOOL_ADDITIONS_META_KEY};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Parse tool names recorded on one message's `_meta` (invalid JSON -> empty).
pub fn added_tool_names(message: &Message) -> Vec<String> {
    let Some(raw) = message
        .metadata
        .as_ref()
        .and_then(|m| m.get(TOOL_ADDITIONS_META_KEY))
    else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

/// Serialize newly unlocked tool names for `ToolOutput::with_meta`.
pub fn encode_tool_additions(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    serde_json::to_string(names).ok()
}

/// Fold the set of unlocked tool names across messages in order.
pub fn unlocked_tool_names<'a, I>(messages: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = &'a Message>,
{
    let mut out = BTreeSet::new();
    for m in messages {
        for name in added_tool_names(m) {
            out.insert(name);
        }
    }
    out
}

/// Fold tool names called by assistant `tool_calls` (keeps historically called
/// deferred tools declared even after older context was trimmed).
pub fn called_tool_names<'a, I>(messages: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = &'a Message>,
{
    let mut out = BTreeSet::new();
    for m in messages {
        if let Some(calls) = &m.tool_calls {
            for call in calls {
                out.insert(call.name.clone());
            }
        }
    }
    out
}

/// Attach still-unlocked tool names to a compaction summary's `_meta`.
pub fn attach_unlocks_to_message(message: &mut Message, unlocked: &BTreeSet<String>) {
    if unlocked.is_empty() {
        return;
    }
    let list: Vec<String> = unlocked.iter().cloned().collect();
    if let Some(encoded) = encode_tool_additions(&list) {
        message
            .metadata
            .get_or_insert_with(Default::default)
            .insert(TOOL_ADDITIONS_META_KEY.to_string(), encoded);
    }
}

/// Policy deciding which registry tools are declared to the model this turn.
#[derive(Clone)]
pub struct ToolExposurePolicy {
    blocklist: Vec<String>,
    defer_patterns: Vec<String>,
    defer_globs: GlobSet,
}

impl ToolExposurePolicy {
    #[must_use]
    pub fn new(blocklist: Vec<String>, defer_patterns: Vec<String>) -> Self {
        let mut builder = GlobSetBuilder::new();
        for pattern in &defer_patterns {
            match GlobBuilder::new(pattern).literal_separator(false).build() {
                Ok(glob) => {
                    builder.add(glob);
                }
                Err(e) => {
                    tracing::warn!("invalid defer_tools pattern '{pattern}': {e}");
                }
            }
        }
        let defer_globs = builder
            .build()
            .unwrap_or_else(|_| GlobSetBuilder::new().build().unwrap());
        Self {
            blocklist,
            defer_patterns,
            defer_globs,
        }
    }

    pub fn is_blocked(&self, name: &str) -> bool {
        !passes_blocklist(name, &self.blocklist)
    }

    /// Effective exposure: config `defer_tools` overrides `Tool::exposure` to
    /// `Deferred` (never overrides `Hidden`).
    pub fn exposure_of(&self, tool: &dyn Tool) -> ToolExposure {
        let base = tool.exposure();
        if base != ToolExposure::Hidden
            && (self.defer_globs.is_match(tool.name())
                || self.defer_patterns.iter().any(|p| p == tool.name()))
        {
            return ToolExposure::Deferred;
        }
        base
    }

    /// Whether a registered tool is declared given folded session state.
    pub fn is_declared(
        &self,
        tool: &dyn Tool,
        unlocked: &BTreeSet<String>,
        called: &BTreeSet<String>,
    ) -> bool {
        let name = tool.name();
        if !passes_blocklist(name, &self.blocklist) {
            return false;
        }
        match self.exposure_of(tool) {
            ToolExposure::Direct => true,
            ToolExposure::Deferred => unlocked.contains(name) || called.contains(name),
            ToolExposure::Hidden => false,
        }
    }

    /// Active `declared` definitions for this turn, sorted by tool name.
    pub fn declared_definitions(
        &self,
        registry: &ToolRegistry,
        unlocked: &BTreeSet<String>,
        called: &BTreeSet<String>,
    ) -> Vec<Arc<ToolDefinition>> {
        let mut defs: Vec<_> = registry
            .tool_snapshot()
            .into_iter()
            .filter(|t| self.is_declared(t.as_ref(), unlocked, called))
            .map(|t| tool_definition(t.as_ref()))
            .collect();
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs
    }

    /// Convenience: fold `messages` (`&Arc<Message>` slice) and compute `declared`.
    pub fn declared_definitions_for_messages(
        &self,
        registry: &ToolRegistry,
        messages: &[Arc<Message>],
    ) -> Vec<Arc<ToolDefinition>> {
        let unlocked = unlocked_tool_names(messages.iter().map(|m| m.as_ref()));
        let called = called_tool_names(messages.iter().map(|m| m.as_ref()));
        self.declared_definitions(registry, &unlocked, &called)
    }

    /// Whether a tool may execute right now (same fold as `declared`).
    pub fn can_execute(
        &self,
        registry: &ToolRegistry,
        name: &str,
        messages: &[Arc<Message>],
    ) -> bool {
        if !passes_blocklist(name, &self.blocklist) {
            return false;
        }
        let Some(tool) = registry.get(name) else {
            return false;
        };
        let unlocked = unlocked_tool_names(messages.iter().map(|m| m.as_ref()));
        let called = called_tool_names(messages.iter().map(|m| m.as_ref()));
        self.is_declared(tool.as_ref(), &unlocked, &called)
    }
}

/// Normalize an MCP input schema so LLM tool APIs accept it as parameters.
/// Mirrors pi `normalizeMcpInputSchema`.
#[must_use]
pub fn normalize_input_schema(schema: &Value) -> Value {
    let mut map = schema.as_object().cloned().unwrap_or_default();
    if !map.get("type").is_some_and(|t| t.is_string()) {
        map.insert("type".to_string(), Value::String("object".to_string()));
    }
    if !map.contains_key("properties") {
        map.insert(
            "properties".to_string(),
            Value::Object(serde_json::Map::new()),
        );
    }
    Value::Object(map)
}

/// Whether every nested `properties` key is accepted by strict tool APIs.
/// Mirrors pi `isMcpInputSchemaDeclarable`; skips value literals under
/// `const`/`enum`/`default`/`examples`.
#[must_use]
pub fn is_input_schema_declarable(schema: &Value) -> bool {
    match schema {
        Value::Array(items) => items.iter().all(is_input_schema_declarable),
        Value::Object(map) => map.iter().all(|(key, value)| {
            if key == "properties" {
                if let Some(props) = value.as_object() {
                    return props.iter().all(|(name, prop)| {
                        is_valid_property_name(name) && is_input_schema_declarable(prop)
                    });
                }
            }
            if matches!(key.as_str(), "const" | "enum" | "default" | "examples") {
                return true;
            }
            is_input_schema_declarable(value)
        }),
        _ => true,
    }
}

fn is_valid_property_name(name: &str) -> bool {
    let len = name.len();
    (1..=64).contains(&len)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

#[cfg(test)]
#[path = "exposure_test.rs"]
mod tests;
